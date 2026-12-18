//! Rig as a plain model client for the Anthropic Messages wire. Rig's async
//! stays inside this adapter; the loop and the ports are synchronous.

use crate::agent::{LanguageModel, ToolSpec};
use crate::model::{
    Cause, DateExtractor, DateOutcome, DocumentDate, DocumentInput, MediaKind, ModelError,
};
use crate::transcript::{AssistantTurn, Continuation, Entry, ToolCall, ToolOutcome};
use rig_core::Model;
use rig_core::completion::{CompletionRequest, CompletionResponse, ToolDefinition};
use rig_core::error::ProviderError;
use rig_core::message::{
    AssistantContent, AssistantMessage, CallId, DocumentContent, DocumentData, DocumentMediaType,
    DocumentSourceKind, Image, ImageMediaType, Message, Text, ToolFunction, ToolName,
    ToolResult as RigToolResult, ToolResultContent, UserContent,
};
use rig_core::providers::anthropic::{AnthropicConfig, Messages};
use serde::Deserialize;
use std::collections::HashSet;
use std::time::Duration;

/// Names the `Continuation` data this adapter writes: Rig's own serialized
/// assistant `Message`, which keeps provider items (thinking signatures, call
/// ids) and the origin Rig checks before replaying them.
const FORMAT: &str = "rig-core-0.47/anthropic-messages";
const MAX_TOKENS: u64 = 1024;
const DATE_INSTRUCTION: &str = "Return the date printed on this Document as YYYY-MM-DD in `document_date`, or null when it shows none.";

pub struct RigAnthropic {
    model: Model<Messages>,
    runtime: tokio::runtime::Runtime,
    timeout: Duration,
}

impl RigAnthropic {
    pub fn new(config: AnthropicConfig, model: &str, timeout: Duration) -> std::io::Result<Self> {
        Ok(Self {
            model: config.client().completion(model),
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            timeout,
        })
    }

    fn call(&self, request: CompletionRequest) -> Result<CompletionResponse, ModelError> {
        let call = self.model.call(request);
        let reply = self
            .runtime
            .block_on(async { tokio::time::timeout(self.timeout, call).await });
        let response = match reply {
            Err(_) => return Err(ModelError::Retryable(Cause::Timeout)),
            Ok(reply) => reply.map_err(|error| classify(&error))?,
        };
        // Rig persists a failed turn (refusal, unknown `stop_reason`) but omits
        // it and its tool results on replay, so it must never be recorded.
        if response.stop().is_failure() {
            return Err(ModelError::Permanent(Cause::InvalidOutput));
        }
        if response
            .finish_reason()
            .is_some_and(|reason| reason.truncated_output())
        {
            return Err(ModelError::Permanent(Cause::Truncated));
        }
        Ok(response)
    }
}

/// Maps Rig's error to a redacted port error. Rig's `Display` includes the
/// provider's raw body, so nothing here formats `error`.
fn classify(error: &ProviderError) -> ModelError {
    let cause = match error {
        ProviderError::Http(_) => Cause::Transport,
        ProviderError::Stalled(_) => Cause::Timeout,
        ProviderError::InvalidAuthentication(_) => Cause::Authentication,
        ProviderError::ProviderResponse(reply) => match reply.status.map(|s| s.as_u16()) {
            Some(429) => Cause::RateLimited,
            // Rig raises InvalidAuthentication only from `verify`; a completion
            // reports 401/403 as a plain ProviderResponse.
            Some(401 | 403) => Cause::Authentication,
            Some(status) if status >= 500 => Cause::Unavailable { status },
            Some(status) => Cause::Rejected { status },
            None => Cause::InvalidResponse,
        },
        ProviderError::Request(_) | ProviderError::UnsupportedOption(_) => Cause::InvalidState,
        _ => Cause::InvalidResponse,
    };
    if error.is_retryable() {
        ModelError::Retryable(cause)
    } else {
        ModelError::Permanent(cause)
    }
}

fn tool_name(name: &str) -> Result<ToolName, ModelError> {
    ToolName::new(name).map_err(|_| ModelError::Permanent(Cause::InvalidState))
}

/// The persisted assistant turn as Rig replays it: the stored Rig message when
/// this adapter wrote it, else a canonical rebuild from the neutral fields.
/// Text and calls always go out in the checked canonical form; only other
/// provider items (the signed thinking block) replay as stored.
fn assistant_message(turn: &AssistantTurn) -> Result<Message, ModelError> {
    let invalid = ModelError::Permanent(Cause::InvalidState);
    // The rules `complete` holds new turns to: ids nonempty and distinct in the
    // turn, arguments that reach the wire unchanged.
    let mut ids = HashSet::new();
    let mut functions = Vec::with_capacity(turn.tool_calls.len());
    for call in &turn.tool_calls {
        let function = ToolFunction::new(tool_name(&call.name)?, call.arguments.clone());
        if call.id.is_empty()
            || !ids.insert(call.id.as_str())
            || function.arguments_value() != call.arguments
        {
            return Err(invalid);
        }
        functions.push(function);
    }
    if let Some(continuation) = turn.continuation.as_ref().filter(|c| c.format == FORMAT) {
        let Ok(Message::Assistant(mut assistant)) = Message::deserialize(&continuation.data) else {
            return Err(invalid);
        };
        // Rig's history adapt drops an `Error` turn and replays only the text
        // of an `Aborted` one, so its calls would rerun or lose their results.
        if assistant
            .stop
            .as_ref()
            .is_some_and(|stop| stop.is_failure())
        {
            return Err(invalid);
        }
        let agrees = assistant.text() == turn.text
            && assistant
                .tool_calls()
                .map(|c| {
                    (
                        // A local id goes out as Rig's own `tool-N`, never the stored one.
                        c.id.provider().map(|p| p.as_str()),
                        c.function.name.as_str(),
                        c.function.arguments_value(),
                    )
                })
                .eq(turn
                    .tool_calls
                    .iter()
                    .map(|c| (Some(c.id.as_str()), c.name.as_str(), c.arguments.clone())));
        if !agrees {
            return Err(invalid);
        }
        // A stored item replays whenever its fingerprint matches the canonical
        // fields, which an edited item keeps, so it must not reach the wire.
        // Other items replay as stored, so they must not pose as a checked kind.
        for part in &mut assistant.content {
            match part {
                AssistantContent::Text(_) | AssistantContent::ToolCall(_) => {
                    *part = part.canonical();
                }
                // Without a current native item (absent, edited or fingerprint
                // mismatch) Rig would send the stored text as an unsigned text block.
                AssistantContent::Reasoning(reasoning) => {
                    let expected = if reasoning.redacted {
                        "redacted_thinking"
                    } else {
                        "thinking"
                    };
                    if part
                        .native_item()
                        .and_then(|i| i.get("type"))
                        .and_then(|t| t.as_str())
                        != Some(expected)
                    {
                        return Err(invalid);
                    }
                }
                // Rig's decoder never makes these kinds opaque.
                AssistantContent::Opaque(opaque)
                    if matches!(
                        opaque.kind(),
                        Some("text" | "tool_use" | "thinking" | "redacted_thinking")
                    ) =>
                {
                    return Err(invalid);
                }
                _ => {}
            }
        }
        return Ok(Message::Assistant(assistant));
    }
    let mut content = Vec::new();
    if !turn.text.is_empty() {
        content.push(AssistantContent::Text(Text::new(&turn.text)));
    }
    for (call, function) in turn.tool_calls.iter().zip(functions) {
        content.push(AssistantContent::ToolCall(
            rig_core::message::ToolCall::from_wire(&call.id, function),
        ));
    }
    Ok(Message::Assistant(AssistantMessage::new(content)))
}

/// Neutral entries as Rig messages. Consecutive tool results share one user
/// message, as the Messages API requires.
fn messages(entries: &[Entry]) -> Result<Vec<Message>, ModelError> {
    let mut messages = Vec::with_capacity(entries.len());
    let mut results = Vec::new();
    for entry in entries {
        let message = match entry {
            Entry::ToolResult(result) => {
                let (text, is_error) = match &result.outcome {
                    ToolOutcome::Succeeded(text) => (text, false),
                    ToolOutcome::Failed(text) => (text, true),
                };
                results.push(UserContent::ToolResult(RigToolResult {
                    call: CallId::from_wire(&result.call_id),
                    name: tool_name(&result.name)?,
                    content: vec![ToolResultContent::Text(Text::new(text))],
                    is_error,
                }));
                continue;
            }
            Entry::User { text } => Message::user(text),
            Entry::Assistant(turn) => assistant_message(turn)?,
        };
        if !results.is_empty() {
            messages.push(Message::User {
                content: std::mem::take(&mut results),
            });
        }
        messages.push(message);
    }
    if !results.is_empty() {
        messages.push(Message::User { content: results });
    }
    Ok(messages)
}

fn request(mut messages: Vec<Message>) -> Result<CompletionRequest, ModelError> {
    let prompt = messages
        .pop()
        .ok_or(ModelError::Permanent(Cause::InvalidState))?;
    Ok(CompletionRequest::new(prompt)
        .messages(messages)
        .max_tokens(MAX_TOKENS))
}

impl LanguageModel for RigAnthropic {
    fn validate(&self, turn: &AssistantTurn) -> Result<(), ModelError> {
        assistant_message(turn).map(drop)
    }

    fn complete(
        &self,
        transcript: &[Entry],
        tools: &[ToolSpec],
    ) -> Result<AssistantTurn, ModelError> {
        let mut request = request(messages(transcript)?)?;
        for tool in tools {
            request = request.tool(ToolDefinition::new(
                tool_name(tool.name)?,
                tool.description,
                tool.parameters.clone(),
            ));
        }
        let response = self.call(request)?;
        let invalid = ModelError::Permanent(Cause::InvalidOutput);
        // Rig gives an empty or in-turn repeated provider id a local one, which
        // replay cannot pair with its result. An id from an earlier turn would
        // share that call's operation identity, and Rig renames it on the wire.
        // Rig repairs malformed arguments to `{}` or a partial object and flags
        // them; running that repair would be an effect the model never asked for.
        let recorded: HashSet<&str> = transcript
            .iter()
            .filter_map(|entry| match entry {
                Entry::Assistant(turn) => Some(turn.tool_calls.iter().map(|c| c.id.as_str())),
                _ => None,
            })
            .flatten()
            .collect();
        if response.tool_calls().any(|call| {
            call.id.is_local()
                || recorded.contains(call.id.wire().as_ref())
                || call.function.invalid_arguments.is_some()
        }) {
            return Err(invalid);
        }
        let tool_calls: Vec<ToolCall> = response
            .tool_calls()
            .map(|call| ToolCall {
                id: call.id.wire().into_owned(),
                name: call.function.name.as_str().to_owned(),
                arguments: call.function.arguments_value(),
            })
            .collect();
        let text = response.text();
        let message = response
            .message()
            .filter(|_| !text.trim().is_empty() || !tool_calls.is_empty())
            .ok_or(invalid)?;
        Ok(AssistantTurn {
            text,
            tool_calls,
            continuation: Some(Continuation {
                format: FORMAT.to_owned(),
                data: serde_json::to_value(&message).map_err(|_| invalid)?,
            }),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DateReply {
    /// `deserialize_with` makes the field required: a missing date is
    /// malformed output, only an explicit null is `Absent`.
    #[serde(deserialize_with = "Option::deserialize")]
    document_date: Option<String>,
}

/// The structured reply as a typed outcome; only an explicit null is `Absent`.
fn date_outcome(text: &str) -> Result<DateOutcome, ModelError> {
    let invalid = ModelError::Permanent(Cause::InvalidOutput);
    let reply: DateReply = serde_json::from_str(text).map_err(|_| invalid)?;
    match reply.document_date {
        None => Ok(DateOutcome::Absent),
        Some(date) => DocumentDate::parse(&date)
            .map(DateOutcome::Found)
            .ok_or(invalid),
    }
}

impl DateExtractor for RigAnthropic {
    fn extract(&self, document: &DocumentInput<'_>) -> Result<DateOutcome, ModelError> {
        use base64::Engine as _;
        let data = DocumentSourceKind::Base64(
            base64::engine::general_purpose::STANDARD.encode(document.bytes),
        );
        let block = match document.kind {
            MediaKind::Pdf => UserContent::Document(DocumentContent {
                data: DocumentData::File(data),
                media_type: Some(DocumentMediaType::PDF),
                additional_params: None,
            }),
            MediaKind::Png | MediaKind::Jpeg => UserContent::Image(Image {
                data,
                media_type: Some(if document.kind == MediaKind::Png {
                    ImageMediaType::PNG
                } else {
                    ImageMediaType::JPEG
                }),
                ..Image::default()
            }),
        };
        let schema = rig_core::schemars::json_schema!({
            "type": "object",
            "properties": { "document_date": { "type": ["string", "null"], "format": "date" } },
            "required": ["document_date"],
            "additionalProperties": false
        });
        let prompt = Message::User {
            content: vec![block, UserContent::text(DATE_INSTRUCTION)],
        };
        let request = CompletionRequest::new(prompt)
            .max_tokens(MAX_TOKENS)
            .output_schema(schema);
        date_outcome(&self.call(request)?.text())
    }
}
