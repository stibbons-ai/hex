//! Error mapping of the model and Slack Web API adapters over real loopback HTTP: each provider
//! response maps to its typed error, and no provider text reaches the error's output.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::thread;
use std::time::Duration;

use hex_adapters::anthropic::{Anthropic, ModelName, ModelSettings};
use hex_adapters::http::Url;
use hex_adapters::secret::Secret;
use hex_adapters::slack::{ADAPTER, SlackWeb};
use hex_application::{ChannelError, ChatChannel, ChatMessage, LanguageModel, ModelError, Role};
use hex_domain::{ChatId, Conversation, MessageText, MessageTs};

const LEAK: &str = "SENTINEL-provider-text";

/// Answers one request with `status` and `body`; returns the base URL.
fn respond(status: u16, body: String) -> Url {
    respond_with(status, String::new(), body)
}

/// Like [`respond`], with extra `headers` lines.
fn respond_with(status: u16, headers: String, body: String) -> Url {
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
            "HTTP/1.1 {status} X\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    Url::http(&format!("http://127.0.0.1:{port}")).unwrap()
}

fn secret(value: &str) -> Secret {
    Secret::parse(value, &value[..value.find('-').unwrap() + 1]).unwrap()
}

fn ask(status: u16, body: String) -> Result<MessageText, ModelError> {
    ask_at(respond(status, body))
}

fn ask_at(api: Url) -> Result<MessageText, ModelError> {
    let settings = ModelSettings {
        api,
        name: ModelName::parse("m").unwrap(),
        max_tokens: 8,
    };
    Anthropic::new(&settings, secret("sk-ant-x"), None).answer(&[ChatMessage {
        role: Role::User,
        text: MessageText::parse("q").unwrap(),
    }])
}

fn post_at(api: Url) -> Result<(), ChannelError> {
    let conversation = Conversation {
        adapter: ADAPTER,
        workspace: ChatId::parse("T1").unwrap(),
        channel: ChatId::parse("D1").unwrap(),
        root: MessageTs::parse("1.2").unwrap(),
    };
    SlackWeb::new(&api, secret("xoxb-x"), None)
        .reply(&conversation, &MessageText::parse("a").unwrap())
}

/// A port nothing listens on any more.
fn closed() -> Url {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    Url::http(&format!("http://127.0.0.1:{port}")).unwrap()
}

/// A listener that never accepts, and the URL pointing at it.
fn untouched() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    (listener, url)
}

/// How many connections reached `listener`.
fn connections(listener: &TcpListener) -> usize {
    // Let in-flight connects land in the backlog.
    thread::sleep(Duration::from_millis(100));
    std::iter::from_fn(|| match listener.accept() {
        Ok(_) => Some(()),
        Err(e) if e.kind() == ErrorKind::WouldBlock => None,
        Err(e) => panic!("{e}"),
    })
    .count()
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
    assert_eq!(ask_at(closed()), Err(ModelError::Transport));
}

/// Valid JSON the adapters would accept, padded past [`hex_adapters::http::MAX_RESPONSE`].
fn oversized(mut fields: serde_json::Value) -> String {
    fields["pad"] = serde_json::json!(LEAK.repeat(2 * 1024 * 1024 / LEAK.len()));
    fields.to_string()
}

#[test]
fn oversized_responses_are_not_read() {
    let answer = oversized(serde_json::json!({
        "content": [{"type": "text", "text": "fine"}], "stop_reason": "end_turn",
    }));
    assert_eq!(ask(200, answer), Err(ModelError::InvalidResponse));
    let posted = oversized(serde_json::json!({"ok": true}));
    assert_eq!(
        post_at(respond(200, posted)),
        Err(ChannelError::InvalidResponse)
    );
}

#[test]
fn redirects_are_not_followed() {
    let (elsewhere, location) = untouched();
    let redirect = || respond_with(302, format!("location: {location}/\r\n"), LEAK.to_owned());
    assert_eq!(ask_at(redirect()), Err(ModelError::InvalidResponse));
    assert_eq!(post_at(redirect()), Err(ChannelError::Status(302)));
    assert_eq!(connections(&elsewhere), 0, "a redirect was followed");
}

/// Set in the child process `the_environment_proxy_is_never_used` starts.
const PROXY_CHILD: &str = "HEX_TEST_PROXY_CHILD";

/// Proxy variables are set only in a child process, so no other test sees them.
#[test]
fn the_environment_proxy_is_never_used() {
    if std::env::var_os(PROXY_CHILD).is_some() {
        assert_eq!(ask(200, turn("end_turn", "fine")).unwrap().as_str(), "fine");
        assert_eq!(post_at(respond(200, r#"{"ok":true}"#.into())), Ok(()));
        // Control: a client with ureq's defaults does go to the proxy, which never answers.
        let default = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_millis(500)))
            .build()
            .new_agent();
        assert!(
            default
                .get(respond(200, "{}".into()).as_str())
                .call()
                .is_err()
        );
        return;
    }
    let (proxy, proxy_url) = untouched();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "the_environment_proxy_is_never_used",
            "--nocapture",
        ])
        .env(PROXY_CHILD, "1")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    for name in ["ALL_PROXY", "HTTPS_PROXY", "HTTP_PROXY"] {
        child
            .env(name, &proxy_url)
            .env(name.to_ascii_lowercase(), &proxy_url);
    }
    let output = child.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    assert_eq!(connections(&proxy), 1, "only the control used the proxy");
}

#[test]
fn slack_responses_map_to_typed_errors_without_response_text() {
    let post = |status, body: &str| post_at(respond(status, body.to_owned()));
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
        (
            200,
            r#"{"ok":false,"error":"private_message_canary"}"#.to_owned(),
            ChannelError::Refused("unknown".into()),
        ),
        (429, LEAK.to_owned(), ChannelError::RateLimited),
        (503, LEAK.to_owned(), ChannelError::Status(503)),
        (200, LEAK.to_owned(), ChannelError::InvalidResponse),
    ] {
        let got = post(status, &body).unwrap_err();
        assert_eq!(got, want);
        assert!(!format!("{got} {got:?}").contains(LEAK));
        assert!(!format!("{got} {got:?}").contains("canary"));
    }
    assert_eq!(post_at(closed()), Err(ChannelError::Transport));
}
