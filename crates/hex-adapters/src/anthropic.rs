//! The language model over Anthropic's Messages API: one unary, non-streamed request per
//! Conversation turn, with the configured model and output limit and no fallback.

use std::time::Duration;

use hex_application::{ChatMessage, LanguageModel, ModelError, Role};
use hex_domain::MessageText;
use serde::Deserialize;
use ureq::Agent;

use crate::http::{self, CallError, Tls, Url};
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
        }
    }
}

#[derive(Deserialize)]
struct Response {
    content: Vec<Block>,
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
}

impl LanguageModel for Anthropic {
    fn answer(&self, messages: &[ChatMessage]) -> Result<MessageText, ModelError> {
        let messages: Vec<_> = messages
            .iter()
            .map(|message| {
                let role = match message.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                };
                serde_json::json!({"role": role, "content": message.text.as_str()})
            })
            .collect();
        let mut body = serde_json::json!({
            "model": self.name.0,
            "max_tokens": self.max_tokens,
        });
        body["messages"] = serde_json::Value::Array(messages);
        let (status, body) = http::post_json(
            &self.agent,
            &self.url,
            &[
                ("x-api-key", self.key.expose()),
                ("anthropic-version", API_VERSION),
            ],
            &body,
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
        // Never quoted in an error: the body holds the answer.
        let response: Response =
            serde_json::from_slice(&body).map_err(|_| ModelError::InvalidResponse)?;
        match response.stop_reason.as_deref() {
            Some("end_turn" | "stop_sequence") => {}
            Some("max_tokens") => return Err(ModelError::Truncated),
            Some("refusal") => return Err(ModelError::Refused),
            _ => return Err(ModelError::InvalidResponse),
        }
        // Thinking and other non-text blocks are not part of the answer.
        let text: String = response
            .content
            .iter()
            .filter(|block| block.kind == "text")
            .filter_map(|block| block.text.as_deref())
            .collect();
        MessageText::parse(&text).map_err(|_| ModelError::InvalidResponse)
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
        let answered = model.answer(&[ChatMessage {
            role: Role::User,
            text: MessageText::parse("q").unwrap(),
        }]);
        assert_eq!(answered, Err(ModelError::Timeout));
    }
}
