//! Error mapping of the model and Slack Web API adapters over real loopback HTTP: each provider
//! response maps to its typed error, and no provider text reaches the error's output.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;

use hex_adapters::anthropic::{Anthropic, ModelName, ModelSettings};
use hex_adapters::http::Url;
use hex_adapters::secret::Secret;
use hex_adapters::slack::SlackWeb;
use hex_application::{ChannelError, ChatChannel, LanguageModel, ModelError};
use hex_domain::{ChatId, Conversation, MessageText, MessageTs};

const LEAK: &str = "SENTINEL-provider-text";

/// Answers one request with `status` and `body`; returns the base URL.
fn respond(status: u16, body: String) -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut length = 0;
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() > 2 {
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                length = n.trim().parse().unwrap();
            }
            line.clear();
        }
        reader.read_exact(&mut vec![0; length]).unwrap();
        let mut stream = stream;
        let _ = write!(
            stream,
            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    Url::http(&format!("http://127.0.0.1:{port}")).unwrap()
}

fn secret(value: &str) -> Secret {
    Secret::parse(value, &value[..value.find('-').unwrap() + 1]).unwrap()
}

fn ask(status: u16, body: String) -> Result<MessageText, ModelError> {
    let settings = ModelSettings {
        api: respond(status, body),
        name: ModelName::parse("m").unwrap(),
        max_tokens: 8,
    };
    Anthropic::new(&settings, secret("sk-ant-x"), None).answer(&MessageText::parse("q").unwrap())
}

fn turn(stop: &str, text: &str) -> String {
    serde_json::json!({
        "content": [{"type": "thinking", "thinking": LEAK}, {"type": "text", "text": text}],
        "stop_reason": stop,
    })
    .to_string()
}

#[test]
fn model_responses_map_to_typed_errors_without_provider_text() {
    assert_eq!(ask(200, turn("end_turn", "fine")).unwrap().as_str(), "fine");
    let leaky = format!(r#"{{"error":{{"message":"{LEAK}"}}}}"#);
    for (status, body, want) in [
        (429, leaky.clone(), ModelError::RateLimited),
        (401, leaky.clone(), ModelError::Authentication),
        (403, leaky.clone(), ModelError::Authentication),
        (400, leaky.clone(), ModelError::Rejected { status: 400 }),
        (529, leaky.clone(), ModelError::Unavailable { status: 529 }),
        (
            200,
            format!("<html>{LEAK}</html>"),
            ModelError::InvalidResponse,
        ),
        (200, turn("max_tokens", LEAK), ModelError::Truncated),
        (200, turn("refusal", LEAK), ModelError::Refused),
        (200, turn("pause_turn", LEAK), ModelError::InvalidResponse),
        (200, turn("end_turn", "  "), ModelError::InvalidResponse),
    ] {
        let got = ask(status, body).unwrap_err();
        assert_eq!(got, want);
        assert!(!format!("{got} {got:?}").contains(LEAK));
    }
    // Nothing listens on the port any more: one failed connection, no retry.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let settings = ModelSettings {
        api: Url::http(&format!("http://127.0.0.1:{closed}")).unwrap(),
        name: ModelName::parse("m").unwrap(),
        max_tokens: 8,
    };
    let refused = Anthropic::new(&settings, secret("sk-ant-x"), None)
        .answer(&MessageText::parse("q").unwrap());
    assert_eq!(refused, Err(ModelError::Transport));
}

#[test]
fn slack_responses_map_to_typed_errors_without_response_text() {
    let conversation = Conversation {
        channel: ChatId::parse("D1").unwrap(),
        root: MessageTs::parse("1.2").unwrap(),
    };
    let post = |status, body: &str| {
        SlackWeb::new(&respond(status, body.to_owned()), secret("xoxb-x"), None)
            .reply(&conversation, &MessageText::parse("a").unwrap())
    };
    assert_eq!(post(200, r#"{"ok":true}"#), Ok(()));
    for (status, body, want) in [
        (
            200,
            r#"{"ok":false,"error":"channel_not_found"}"#.to_owned(),
            ChannelError::Refused("channel_not_found".into()),
        ),
        (
            200,
            format!(r#"{{"ok":false,"error":"{LEAK}"}}"#),
            ChannelError::Refused("unknown".into()),
        ),
        (429, LEAK.to_owned(), ChannelError::RateLimited),
        (503, LEAK.to_owned(), ChannelError::Status(503)),
        (200, LEAK.to_owned(), ChannelError::InvalidResponse),
    ] {
        let got = post(status, &body).unwrap_err();
        assert_eq!(got, want);
        assert!(!format!("{got} {got:?}").contains(LEAK));
    }
}
