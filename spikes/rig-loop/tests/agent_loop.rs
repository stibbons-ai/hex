//! The loop's own guards over an in-memory store and fake ports: the tool-call
//! bound and inconsistent persisted results.

use rig_loop::agent::{
    self, LanguageModel, Limits, LoopError, ToolInfraError, ToolRunner, ToolSpec,
};
use rig_loop::model::ModelError;
use rig_loop::transcript::{
    AssistantTurn, Entry, ToolCall, ToolOutcome, ToolResult, TranscriptStore,
};
use serde_json::json;
use std::cell::Cell;
use std::io;

struct Memory(Vec<Entry>);

impl TranscriptStore for Memory {
    fn load(&self) -> io::Result<Vec<Entry>> {
        Ok(self.0.clone())
    }

    fn append(&mut self, entry: Entry) -> io::Result<()> {
        self.0.push(entry);
        Ok(())
    }
}

/// Always asks for five tool calls; counts its calls.
struct Greedy(Cell<usize>);

impl LanguageModel for Greedy {
    fn validate(&self, _: &AssistantTurn) -> Result<(), ModelError> {
        Ok(())
    }

    fn complete(&self, _: &[Entry], _: &[ToolSpec]) -> Result<AssistantTurn, ModelError> {
        self.0.set(self.0.get() + 1);
        Ok(turn(&["c1", "c2", "c3", "c4", "c5"]))
    }
}

#[derive(Default)]
struct Tools(Vec<String>);

impl ToolRunner for Tools {
    fn specs(&self) -> &[ToolSpec] {
        &[]
    }

    fn run(&mut self, call: &ToolCall) -> Result<ToolOutcome, ToolInfraError> {
        self.0.push(call.id.clone());
        Ok(ToolOutcome::Succeeded("ok".into()))
    }
}

fn turn(ids: &[&str]) -> AssistantTurn {
    AssistantTurn {
        text: String::new(),
        tool_calls: ids
            .iter()
            .map(|id| ToolCall {
                id: (*id).into(),
                name: "lookup".into(),
                arguments: json!({}),
            })
            .collect(),
        continuation: None,
    }
}

fn result(id: &str) -> Entry {
    Entry::ToolResult(ToolResult {
        call_id: id.into(),
        name: "lookup".into(),
        outcome: ToolOutcome::Succeeded("ok".into()),
    })
}

const LIMITS: Limits = Limits {
    max_model_calls: 8,
    max_tool_calls: 3,
};

#[test]
fn tool_call_limit_bounds_calls_within_one_turn_and_survives_resume() {
    let mut store = Memory(vec![Entry::User { text: "go".into() }]);
    let model = Greedy(Cell::new(0));
    let mut tools = Tools::default();
    let error = agent::run(&mut store, &model, &mut tools, LIMITS).unwrap_err();
    assert!(matches!(error, LoopError::ToolCallLimit(3)), "{error}");
    assert_eq!(tools.0, ["c1", "c2", "c3"]);
    assert_eq!(model.0.get(), 1);

    // Resume from the same persisted state: no further effect, no model call.
    let mut resumed = Tools::default();
    let error = agent::run(&mut store, &model, &mut resumed, LIMITS).unwrap_err();
    assert!(matches!(error, LoopError::ToolCallLimit(3)), "{error}");
    assert!(resumed.0.is_empty());
    assert_eq!(model.0.get(), 1);
    assert_eq!(store.0.len(), 5);
}

#[test]
fn results_that_do_not_answer_the_calls_in_order_are_inconsistent() {
    let user = || Entry::User { text: "go".into() };
    let assistant = || Entry::Assistant(turn(&["c1", "c2"]));
    for entries in [
        // More results than calls.
        vec![
            user(),
            assistant(),
            result("c1"),
            result("c2"),
            result("c3"),
        ],
        // Out of order.
        vec![user(), assistant(), result("c2")],
        // Unknown id.
        vec![user(), assistant(), result("c1"), result("zz")],
        // A non-result between the calls and their results.
        vec![user(), assistant(), user()],
    ] {
        let before = entries.len();
        let mut store = Memory(entries);
        let model = Greedy(Cell::new(0));
        let mut tools = Tools::default();
        let error = agent::run(&mut store, &model, &mut tools, LIMITS).unwrap_err();
        assert!(matches!(error, LoopError::InconsistentState), "{error}");
        assert!(tools.0.is_empty());
        assert_eq!(model.0.get(), 0);
        assert_eq!(store.0.len(), before);
    }
}
