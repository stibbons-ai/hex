//! The application-owned agent loop: provider-independent, synchronous, and
//! resumable from whatever the store holds.

use crate::model::ModelError;
use crate::transcript::{AssistantTurn, Entry, ToolCall, ToolOutcome, ToolResult, TranscriptStore};
use std::fmt;
use std::io;

pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: serde_json::Value,
}

pub trait LanguageModel {
    /// Refuses a persisted turn whose stored continuation disagrees with its
    /// neutral text and ordered calls; other provider data is not checked.
    fn validate(&self, turn: &AssistantTurn) -> Result<(), ModelError>;

    fn complete(
        &self,
        transcript: &[Entry],
        tools: &[ToolSpec],
    ) -> Result<AssistantTurn, ModelError>;
}

/// Infrastructure failure of a tool: ends the run instead of reaching the model.
#[derive(Debug)]
pub struct ToolInfraError {
    pub tool: String,
}

pub trait ToolRunner {
    fn specs(&self) -> &[ToolSpec];
    /// Runs one call. `call.id` is the stable operation identity: a crash after
    /// the effect and before the result is saved re-runs the call with it. The
    /// model port refuses a new turn reusing a recorded id.
    fn run(&mut self, call: &ToolCall) -> Result<ToolOutcome, ToolInfraError>;
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_model_calls: usize,
    pub max_tool_calls: usize,
}

#[derive(Debug)]
pub enum LoopError {
    Store(io::Error),
    Model(ModelError),
    Tool(ToolInfraError),
    ModelCallLimit(usize),
    ToolCallLimit(usize),
    /// Persisted results do not answer the calls before them in order.
    InconsistentState,
}

impl fmt::Display for LoopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(f, "store failure: {}", error.kind()),
            Self::Model(error) => write!(f, "{error}"),
            Self::Tool(error) => write!(f, "tool infrastructure failure in {}", error.tool),
            Self::ModelCallLimit(limit) => write!(f, "model call limit of {limit} reached"),
            Self::ToolCallLimit(limit) => write!(f, "tool call limit of {limit} reached"),
            Self::InconsistentState => f.write_str("persisted tool results are inconsistent"),
        }
    }
}

enum Next<'a> {
    CallModel,
    RunTool(&'a AssistantTurn, &'a ToolCall),
    Done(&'a AssistantTurn),
}

/// The step the persisted Conversation needs next. Recorded work is never
/// selected again.
fn next(entries: &[Entry]) -> Result<Next<'_>, LoopError> {
    let Some((at, turn)) = entries
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, e)| match e {
            Entry::Assistant(turn) => Some((at, turn)),
            _ => None,
        })
    else {
        return Ok(Next::CallModel);
    };
    let results = &entries[at + 1..];
    if results.len() > turn.tool_calls.len() {
        return Err(LoopError::InconsistentState);
    }
    for (call, entry) in turn.tool_calls.iter().zip(results) {
        match entry {
            Entry::ToolResult(result) if result.call_id == call.id => {}
            _ => return Err(LoopError::InconsistentState),
        }
    }
    Ok(match turn.tool_calls.get(results.len()) {
        Some(call) => Next::RunTool(turn, call),
        None if turn.tool_calls.is_empty() => Next::Done(turn),
        None => Next::CallModel,
    })
}

/// Drives the Conversation in `store` to a final answer. The latest assistant
/// turn is validated by the model before a tool runs or its answer returns
/// (`complete` validates every turn it sends). Each model reply and
/// each tool result is saved before the next step; limits count persisted
/// steps, so a restart cannot reset them.
pub fn run(
    store: &mut dyn TranscriptStore,
    model: &dyn LanguageModel,
    tools: &mut dyn ToolRunner,
    limits: Limits,
) -> Result<String, LoopError> {
    loop {
        let entries = store.load().map_err(LoopError::Store)?;
        let entry = match next(&entries)? {
            Next::Done(turn) => {
                model.validate(turn).map_err(LoopError::Model)?;
                return Ok(turn.text.clone());
            }
            Next::CallModel => {
                let calls = entries
                    .iter()
                    .filter(|e| matches!(e, Entry::Assistant(_)))
                    .count();
                if calls >= limits.max_model_calls {
                    return Err(LoopError::ModelCallLimit(limits.max_model_calls));
                }
                Entry::Assistant(
                    model
                        .complete(&entries, tools.specs())
                        .map_err(LoopError::Model)?,
                )
            }
            Next::RunTool(turn, call) => {
                // Before any effect: a tool must not run from a turn the
                // next request would replay differently.
                model.validate(turn).map_err(LoopError::Model)?;
                let runs = entries
                    .iter()
                    .filter(|e| matches!(e, Entry::ToolResult(_)))
                    .count();
                if runs >= limits.max_tool_calls {
                    return Err(LoopError::ToolCallLimit(limits.max_tool_calls));
                }
                let outcome = tools.run(call).map_err(LoopError::Tool)?;
                Entry::ToolResult(ToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    outcome,
                })
            }
        };
        store.append(entry).map_err(LoopError::Store)?;
    }
}
