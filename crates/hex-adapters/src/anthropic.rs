//! The language model over Anthropic's Messages API: one unary, non-streamed request per
//! model attempt, with the configured model and output limit and no fallback. A message
//! can take multiple attempts and tool rounds.

use std::collections::HashSet;
use std::time::Duration;

use hex_application::{
    ChatMessage, Continuation, LanguageModel, ModelError, ModelTurn, ProviderCallId, RecordedTurn,
    ToolCall, ToolCalls, ToolDescription, ToolOutcome, Turn,
};
use hex_domain::MessageText;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use ureq::Agent;

use crate::http::{self, CallError, Tls, Url};
use crate::object;
use crate::secret::Secret;

/// Deadline for one model call, the response body included.
pub const MODEL_DEADLINE: Duration = Duration::from_secs(120);
/// API version sent with every request.
const API_VERSION: &str = "2026-10-21";
/// Largest configurable output limit, in tokens; its answers fit [`hex_domain::MAX_TEXT`].
pub const MAX_OUTPUT_TOKENS: u32 = 4096;

/// A configured model id: 1 to 128 of `A-Z`, `a-z`, `0-9`, `.`, `-`, `_`, `:` and `@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelName(String);

impl ModelName {
    pub fn parse(text: &str) -> Option<Self> {
        let valid = (1..=128).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_:@".contains(&b));
        valid.then(|| Self(text.to_owned()))
    }
}

/// Validated model settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSettings {
    pub api: Url,
    pub name: ModelName,
    /// 1 to [`MAX_OUTPUT_TOKENS`].
    pub max_tokens: u32,
}

pub struct Anthropic {
    agent: Agent,
    url: String,
    key: Secret,
    name: ModelName,
    max_tokens: u32,
    continuation_format: String,
}

impl Anthropic {
    pub fn new(settings: &ModelSettings, key: Secret, tls: Option<&Tls>) -> Self {
        Self::with_deadline(settings, key, tls, MODEL_DEADLINE)
    }

    fn with_deadline(
        settings: &ModelSettings,
        key: Secret,
        tls: Option<&Tls>,
        deadline: Duration,
    ) -> Self {
        Self {
            agent: http::agent(tls, deadline),
            url: settings.api.join("v1/messages"),
            key,
            name: settings.name.clone(),
            max_tokens: settings.max_tokens,
            continuation_format: format!("anthropic:{}", settings.name.0),
        }
    }
}

#[derive(Deserialize)]
struct Response<'a> {
    #[serde(borrow)]
    content: &'a RawValue,
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
    id: Option<String>,
    name: Option<String>,
    #[serde(borrow)]
    input: Option<&'a RawValue>,
}

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    max_tokens: u32,
    messages: Vec<Message<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<RequestTool<'a>>,
}

#[derive(Serialize)]
struct RequestTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: &'a RawValue,
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'static str,
    content: Content<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Content<'a> {
    Text(&'a str),
    Blocks(Vec<RequestBlock<'a>>),
    Opaque(&'a RawValue),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RequestBlock<'a> {
    Text {
        text: &'a str,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: &'a RawValue,
    },
    ToolResult {
        tool_use_id: &'a str,
        content: &'a str,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

impl Anthropic {
    fn messages<'a>(&self, history: &'a [ChatMessage]) -> Result<Vec<Message<'a>>, ModelError> {
        let mut messages = Vec::with_capacity(history.len());
        for entry in history {
            match entry {
                ChatMessage::Question(text) => messages.push(Message {
                    role: "user",
                    content: Content::Text(text.as_str()),
                }),
                ChatMessage::Turn(turn) => {
                    messages.push(Message {
                        role: "assistant",
                        content: self.content(turn)?,
                    });
                    if let Turn::Tools { calls, .. } = turn {
                        let results = calls
                            .as_slice()
                            .iter()
                            .map(|record| {
                                let (content, is_error) = match &record.outcome {
                                    Some(ToolOutcome::Succeeded(text)) => (text.as_str(), false),
                                    Some(ToolOutcome::Failed(text)) => (text.as_str(), true),
                                    None => {
                                        return Err(ModelError::InvalidHistory(
                                            "tool call without an outcome",
                                        ));
                                    }
                                };
                                Ok(RequestBlock::ToolResult {
                                    tool_use_id: record.call.provider_id.as_str(),
                                    content,
                                    is_error,
                                })
                            })
                            .collect::<Result<_, _>>()?;
                        messages.push(Message {
                            role: "user",
                            content: Content::Blocks(results),
                        });
                    }
                }
            }
        }
        Ok(messages)
    }

    fn content<'a>(&self, turn: &'a RecordedTurn) -> Result<Content<'a>, ModelError> {
        let continuation = match turn {
            Turn::Answer { continuation, .. } | Turn::Tools { continuation, .. } => continuation,
        };
        // Thinking and signatures are model-specific. Replay the entire content array unchanged.
        if let Some(continuation) = continuation
            && continuation.format == self.continuation_format
        {
            if !continuation.data.trim_start().starts_with('[') {
                return Err(ModelError::InvalidHistory(
                    "continuation is not a JSON array",
                ));
            }
            return serde_json::from_str(&continuation.data)
                .map(Content::Opaque)
                .map_err(|_| ModelError::InvalidHistory("continuation is not a JSON array"));
        }
        match turn {
            Turn::Answer { text, .. } => Ok(Content::Text(text.as_str())),
            Turn::Tools { text, calls, .. } => {
                let mut blocks =
                    Vec::with_capacity(calls.as_slice().len() + usize::from(text.is_some()));
                if let Some(text) = text {
                    blocks.push(RequestBlock::Text {
                        text: text.as_str(),
                    });
                }
                for record in calls.as_slice() {
                    let call = &record.call;
                    blocks.push(RequestBlock::ToolUse {
                        id: call.provider_id.as_str(),
                        name: &call.name,
                        input: object(&call.arguments).ok_or(ModelError::InvalidHistory(
                            "tool arguments are not a JSON object",
                        ))?,
                    });
                }
                Ok(Content::Blocks(blocks))
            }
        }
    }

    fn decode(&self, body: &[u8]) -> Result<ModelTurn, ModelError> {
        let response: Response<'_> =
            serde_json::from_slice(body).map_err(|_| ModelError::InvalidResponse)?;
        let blocks: Vec<Block<'_>> = serde_json::from_str(response.content.get())
            .map_err(|_| ModelError::InvalidResponse)?;
        let stop = response.stop_reason.as_deref();
        let mut answer = String::new();
        let mut ids = HashSet::new();
        let mut calls = Vec::new();
        for block in &blocks {
            match block.kind.as_str() {
                "text" => {
                    answer.push_str(block.text.as_deref().ok_or(ModelError::InvalidResponse)?)
                }
                "tool_use" => {
                    let id = block.id.as_deref().ok_or(ModelError::InvalidResponse)?;
                    let provider_id =
                        ProviderCallId::parse(id).ok_or(ModelError::InvalidResponse)?;
                    if stop != Some("tool_use") || !ids.insert(id) {
                        return Err(ModelError::InvalidResponse);
                    }
                    let name = block
                        .name
                        .as_ref()
                        .filter(|name| !name.is_empty())
                        .ok_or(ModelError::InvalidResponse)?;
                    let input = block
                        .input
                        .filter(|input| input.get().starts_with('{'))
                        .ok_or(ModelError::InvalidResponse)?;
                    calls.push(ToolCall {
                        provider_id,
                        name: name.clone(),
                        arguments: input.get().into(),
                    });
                }
                _ => {}
            }
        }
        let continuation = || {
            Some(Continuation {
                format: self.continuation_format.clone(),
                data: response.content.get().into(),
            })
        };
        let text = || MessageText::parse(&answer).map_err(|_| ModelError::InvalidResponse);
        match stop {
            Some("end_turn" | "stop_sequence") => Ok(Turn::Answer {
                text: text()?,
                continuation: continuation(),
            }),
            Some("tool_use") => Ok(Turn::Tools {
                calls: ToolCalls::new(calls).ok_or(ModelError::InvalidResponse)?,
                text: if answer.trim().is_empty() {
                    None
                } else {
                    Some(text()?)
                },
                continuation: continuation(),
            }),
            Some("max_tokens") => Err(ModelError::Truncated),
            Some("refusal") => Err(ModelError::Refused),
            _ => Err(ModelError::InvalidResponse),
        }
    }
}

impl LanguageModel for Anthropic {
    fn turn(
        &self,
        history: &[ChatMessage],
        tools: &[&ToolDescription],
    ) -> Result<ModelTurn, ModelError> {
        let request = Request {
            model: &self.name.0,
            max_tokens: self.max_tokens,
            messages: self.messages(history)?,
            tools: tools
                .iter()
                .map(|tool| {
                    Ok(RequestTool {
                        name: tool.name,
                        description: tool.description,
                        input_schema: object(tool.schema).ok_or(ModelError::InvalidTool)?,
                    })
                })
                .collect::<Result<_, _>>()?,
        };
        // Encoding to memory only sees strings, numbers, booleans and validated RawValue JSON.
        // Keep the error path in case the request types change.
        let request = serde_json::to_vec(&request)
            .map_err(|_| ModelError::InvalidHistory("request encoding"))?;
        let (status, body) = http::post_json_bytes(
            &self.agent,
            &self.url,
            &[
                ("x-api-key", self.key.expose()),
                ("anthropic-version", API_VERSION),
            ],
            &request,
        )
        .map_err(|e| match e {
            CallError::Timeout => ModelError::Timeout,
            CallError::Transport => ModelError::Transport,
            CallError::TooLarge => ModelError::InvalidResponse,
        })?;
        match status {
            200 => {}
            429 => return Err(ModelError::RateLimited),
            401 | 403 => return Err(ModelError::Authentication),
            400..=499 => return Err(ModelError::Rejected { status }),
            500.. => return Err(ModelError::Unavailable { status }),
            _ => return Err(ModelError::InvalidResponse),
        }
        self.decode(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_names_are_validated() {
        assert!(ModelName::parse("claude-sonnet-4-5@20250929").is_some());
        for bad in ["", "a b", "x/y", &"a".repeat(129)] {
            assert_eq!(ModelName::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_stalled_provider_times_out() {
        // Accepted by the kernel, never answered.
        let stalled = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let settings = ModelSettings {
            api: Url::http(&format!(
                "http://127.0.0.1:{}",
                stalled.local_addr().unwrap().port()
            ))
            .unwrap(),
            name: ModelName::parse("m").unwrap(),
            max_tokens: 8,
        };
        let key = Secret::parse("sk-ant-x", "sk-ant-").unwrap();
        let model = Anthropic::with_deadline(&settings, key, None, Duration::from_millis(300));
        let answered = model.turn(
            &[ChatMessage::Question(MessageText::parse("q").unwrap())],
            &[],
        );
        assert_eq!(answered, Err(ModelError::Timeout));
    }
}
