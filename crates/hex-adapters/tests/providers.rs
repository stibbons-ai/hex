//! Error mapping of the model and Slack Web API adapters over real loopback HTTP: each provider
//! response maps to its typed error, and no provider text reaches the error's output.

use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use hex_adapters::anthropic::{Anthropic, ModelName, ModelSettings};
use hex_adapters::http::Url;
use hex_adapters::secret::Secret;
use hex_adapters::slack::{ADAPTER, SlackWeb};
use hex_application::{
    ChannelError, ChatChannel, ChatMessage, Continuation, LanguageModel, ModelError, ModelTurn,
    ProviderCallId, RecordedCall, ToolCall, ToolCalls, ToolDescription, ToolOutcome, Turn,
};
use hex_domain::{ChatId, Conversation, MessageText, MessageTs};
use serde_json::{Value, json};

const LEAK: &str = "SENTINEL-provider-text";

/// Answers one request with `status` and `body`; returns the base URL.
fn respond(status: u16, body: String) -> Url {
    respond_with(status, String::new(), body)
}

/// Like [`respond`], with extra `headers` lines.
fn respond_with(status: u16, headers: String, body: String) -> Url {
    request_peer(status, headers, body).0
}

fn request_peer(status: u16, headers: String, body: String) -> (Url, Receiver<Vec<u8>>) {
    let (observed, request) = mpsc::channel();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let _ = observed.send(read_post(&mut reader).unwrap().unwrap());
        let _ = write!(
            reader.get_mut(),
            "HTTP/1.1 {status} X\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    (
        Url::http(&format!("http://127.0.0.1:{port}")).unwrap(),
        request,
    )
}

fn read_post(reader: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    assert!(line.starts_with("POST "), "{line}");
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line)?, 0, "incomplete POST headers");
        if line == "\r\n" {
            break;
        }
        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
            length = Some(n.trim().parse().unwrap());
        }
    }
    let mut bytes = vec![0; length.expect("POST content length")];
    reader.read_exact(&mut bytes)?;
    Ok(Some(bytes))
}

/// Returns the connection index of each fully received POST, including any retry after loss.
fn lost_reply_receipts(warmup: Option<&str>, call: impl FnOnce(Url)) -> Vec<usize> {
    let (listener, url) = untouched();
    let (finish, finished) = mpsc::channel::<()>();
    let (mut warmup, mut receipts) = (warmup.map(str::to_owned), Vec::new());
    let peer = thread::spawn(move || {
        let mut connection = 0;
        loop {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    match finished.recv_timeout(Duration::from_millis(1)) {
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return receipts,
                        Ok(()) => unreachable!(),
                    }
                }
                Err(e) => panic!("{e}"),
            };
            // macOS inherits nonblocking mode from the listener, bypassing read timeouts.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            assert!(!read_post(&mut reader).unwrap().unwrap().is_empty());
            receipts.push(connection);
            if let Some(body) = warmup.take() {
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: keep-alive\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                match read_post(&mut reader) {
                    Ok(Some(body)) => {
                        assert!(!body.is_empty());
                        receipts.push(connection);
                    }
                    Ok(None) => {}
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(e) => panic!("{e}"),
                }
            }
            // Drop this stream without responding to the last complete POST.
            connection += 1;
        }
    });
    call(Url::http(&url).unwrap());
    // Keep serving after the adapter returns so a late retry is counted, not left in the backlog.
    thread::sleep(Duration::from_millis(100));
    drop(finish);
    peer.join().unwrap()
}

fn secret(value: &str) -> Secret {
    Secret::parse(value, &value[..value.find('-').unwrap() + 1]).unwrap()
}

fn ask(status: u16, body: String) -> Result<ModelTurn, ModelError> {
    ask_at(respond(status, body))
}

fn ask_at(api: Url) -> Result<ModelTurn, ModelError> {
    model(api, "m").turn(&[question()], &[])
}

fn question() -> ChatMessage {
    ChatMessage::Question(MessageText::parse("q").unwrap())
}

fn model(api: Url, name: &str) -> Anthropic {
    let settings = ModelSettings {
        api,
        name: ModelName::parse(name).unwrap(),
        max_tokens: 8,
    };
    Anthropic::new(&settings, secret("sk-ant-x"), None)
}

fn post_at(api: Url) -> Result<(), ChannelError> {
    reply(&SlackWeb::new(&api, secret("xoxb-x"), None))
}

fn reply(slack: &SlackWeb) -> Result<(), ChannelError> {
    let conversation = Conversation {
        adapter: ADAPTER,
        workspace: ChatId::parse("T1").unwrap(),
        channel: ChatId::parse("D1").unwrap(),
        root: MessageTs::parse("1.2").unwrap(),
    };
    slack.reply(&conversation, &MessageText::parse("a").unwrap())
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
fn model_does_not_repeat_a_post_after_losing_the_reply() {
    let answer = turn("end_turn", "fine");
    let receipts = [None, Some(answer.as_str())].map(|warmup| {
        lost_reply_receipts(warmup, |api| {
            let model = model(api, "m");
            if warmup.is_some() {
                model.turn(&[question()], &[]).unwrap();
            }
            assert_eq!(model.turn(&[question()], &[]), Err(ModelError::Transport));
        })
    });
    assert_eq!(receipts, [vec![0], vec![0, 0]], "POSTs by connection");
}

#[test]
fn slack_does_not_repeat_a_post_after_losing_the_reply() {
    let receipts = [None, Some(r#"{"ok":true}"#)].map(|warmup| {
        lost_reply_receipts(warmup, |api| {
            let slack = SlackWeb::new(&api, secret("xoxb-x"), None);
            if warmup.is_some() {
                reply(&slack).unwrap();
            }
            assert_eq!(reply(&slack), Err(ChannelError::Transport));
        })
    });
    assert_eq!(receipts, [vec![0], vec![0, 0]], "POSTs by connection");
}

#[test]
fn model_responses_map_to_typed_errors_without_provider_text() {
    let Turn::Answer { text, .. } = ask(200, turn("end_turn", "fine")).unwrap() else {
        panic!("expected an answer")
    };
    assert_eq!(text.as_str(), "fine");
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

#[test]
fn replays_verbatim_thinking_and_grouped_results_or_rebuilds_for_another_model() {
    let raw = r#"[ {"type":"thinking","signature":"signed","thinking":"private"}, {"type":"text","text":"before"}, {"type":"tool_use","id":"a","name":"lookup","input":{"x":1}}, {"type":"tool_use","id":"b","name":"lookup","input":{}} ]"#;
    let Turn::Tools {
        text,
        calls,
        continuation,
    } = ask(
        200,
        format!(r#"{{"content":{raw},"stop_reason":"tool_use"}}"#),
    )
    .unwrap()
    else {
        panic!("expected tools")
    };
    assert_eq!(continuation.as_ref().unwrap().data, raw);
    let mut recorded = calls.as_slice().iter().cloned();
    let history = [
        question(),
        ChatMessage::Turn(Turn::Tools {
            text,
            continuation,
            calls: ToolCalls::new(vec![
                RecordedCall {
                    call: recorded.next().unwrap(),
                    outcome: Some(ToolOutcome::Succeeded("found".into())),
                },
                RecordedCall {
                    call: recorded.next().unwrap(),
                    outcome: Some(ToolOutcome::Failed("not found".into())),
                },
            ])
            .unwrap(),
        }),
        ChatMessage::Question(MessageText::parse("next question").unwrap()),
    ];
    let tool = ToolDescription {
        name: "lookup",
        description: "Look up a fixture",
        schema: r#"{"type":"object"}"#,
    };
    let original: Value = serde_json::from_str(raw).unwrap();
    let rebuilt = json!([
        {"type":"text","text":"before"},
        {"type":"tool_use","id":"a","name":"lookup","input":{"x":1}},
        {"type":"tool_use","id":"b","name":"lookup","input":{}},
    ]);
    for (name, content) in [("m", original), ("changed", rebuilt)] {
        let (api, request) = request_peer(200, String::new(), turn("end_turn", "done"));
        assert!(matches!(
            model(api, name).turn(&history, &[&tool]),
            Ok(Turn::Answer { .. })
        ));
        let sent = request.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&sent).unwrap(),
            json!({
                "model": name, "max_tokens": 8,
                "tools": [{"name": "lookup", "description": "Look up a fixture", "input_schema":{"type":"object"}}],
                "messages": [
                    {"role":"user","content":"q"},
                    {"role":"assistant","content":content},
                    {"role":"user","content":[
                        {"type":"tool_result","tool_use_id":"a","content":"found"},
                        {"type":"tool_result","tool_use_id":"b","content":"not found","is_error":true},
                    ]},
                    {"role":"user","content":"next question"},
                ],
            })
        );
        assert_eq!(String::from_utf8(sent).unwrap().contains(raw), name == "m");
    }
}

#[test]
fn replays_recorded_answers_verbatim_or_as_plain_text_after_model_change() {
    let raw = r#"[ {"type":"thinking","signature":"signed","thinking":"private"}, {"type":"text","text":"recorded "}, {"type":"text","text":"answer"} ]"#;
    let Turn::Answer { text, continuation } = ask(
        200,
        format!(r#"{{"content":{raw},"stop_reason":"end_turn"}}"#),
    )
    .unwrap() else {
        panic!("expected an answer");
    };
    let history = [
        question(),
        ChatMessage::Turn(Turn::Answer {
            text: MessageText::parse("legacy answer").unwrap(),
            continuation: None,
        }),
        ChatMessage::Question(MessageText::parse("second question").unwrap()),
        ChatMessage::Turn(Turn::Answer { text, continuation }),
        ChatMessage::Question(MessageText::parse("last question").unwrap()),
    ];
    let original: Value = serde_json::from_str(raw).unwrap();
    for (name, content) in [("m", original), ("changed", json!("recorded answer"))] {
        let (api, request) = request_peer(200, String::new(), turn("end_turn", "done"));
        assert!(matches!(
            model(api, name).turn(&history, &[]),
            Ok(Turn::Answer { .. })
        ));
        let sent = request.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&sent).unwrap(),
            json!({
                "model": name, "max_tokens": 8,
                "messages": [
                    {"role":"user","content":"q"},
                    {"role":"assistant","content":"legacy answer"},
                    {"role":"user","content":"second question"},
                    {"role":"assistant","content":content},
                    {"role":"user","content":"last question"},
                ],
            })
        );
        let sent = String::from_utf8(sent).unwrap();
        if name == "m" {
            assert!(sent.contains(raw));
        } else {
            assert!(!sent.contains("private"));
            assert!(!sent.contains("signed"));
        }
    }
}

#[test]
fn rejects_inconsistent_tool_stops_bad_ids_and_non_object_arguments() {
    let block = |id, input| json!({"type":"tool_use","name":"lookup","id":id,"input":input});
    let valid = block("a", json!({}));
    for (stop, content) in [
        ("tool_use", json!([{"type":"text","text":LEAK}])),
        ("end_turn", json!([valid.clone()])),
        ("max_tokens", json!([valid.clone()])),
        ("tool_use", json!([block("", json!({}))])),
        ("tool_use", json!([block("\0a", json!({}))])),
        ("tool_use", json!([block("a\0b", json!({}))])),
        ("tool_use", json!([block("a\nb", json!({}))])),
        (
            "tool_use",
            json!([{"type":"text","text":"x".repeat(hex_domain::MAX_TEXT + 1)}, valid.clone()]),
        ),
        ("tool_use", json!([valid.clone(), valid])),
        ("tool_use", json!([block("a", json!([LEAK]))])),
        ("end_turn", json!([{"type":"text"}])),
        ("end_turn", json!([{"type":"text","text":"fine"}, 42])),
        ("end_turn", json!({"type":"text","text":"fine"})),
        ("tool_use", json!([{"type":"tool_use","id":"a","input":{}}])),
        (
            "tool_use",
            json!([{"type":"tool_use","id":"a","name":"","input":{}}]),
        ),
        (
            "tool_use",
            json!([{"type":"tool_use","name":"lookup","input":{}}]),
        ),
        (
            "tool_use",
            json!([{"type":"tool_use","id":"a","name":"lookup"}]),
        ),
    ] {
        let error = ask(
            200,
            json!({"content": content, "stop_reason":stop}).to_string(),
        )
        .unwrap_err();
        assert_eq!(error, ModelError::InvalidResponse);
        assert!(!format!("{error} {error:?}").contains(LEAK));
    }
}

#[test]
fn stop_sequence_returns_an_answer() {
    assert!(matches!(
        ask(200, turn("stop_sequence", "answer")),
        Ok(Turn::Answer { text, .. }) if text.as_str() == "answer"
    ));
}

#[test]
fn invalid_local_tool_history_and_schema_never_reach_the_provider() {
    let (listener, api) = untouched();
    let model = model(Url::http(&api).unwrap(), "m");
    let broken_array = format!("[\"{LEAK}\"");
    let array = r#"["SENTINEL-provider-text"]"#;
    let object = format!("{{\"{LEAK}\":null}}");
    let broken_object = r#"{"SENTINEL-provider-text""#;
    let bad_continuation = "continuation is not a JSON array";
    let missing_outcome = "tool call without an outcome";
    let bad_arguments = "tool arguments are not a JSON object";
    for (continuation, arguments, outcome, schema, cause) in [
        (
            Some(broken_array.as_str()),
            "{}",
            Some("ok"),
            "{}",
            Some(bad_continuation),
        ),
        (
            Some(object.as_str()),
            "{}",
            Some("ok"),
            "{}",
            Some(bad_continuation),
        ),
        (None, object.as_str(), None, "{}", Some(missing_outcome)),
        (None, array, Some("ok"), "{}", Some(bad_arguments)),
        (None, "{}", Some("ok"), array, None),
        (None, broken_object, Some("ok"), "{}", Some(bad_arguments)),
        (None, "{}", Some("ok"), broken_object, None),
    ] {
        let history = [
            question(),
            ChatMessage::Turn(Turn::Tools {
                text: None,
                calls: ToolCalls::new(vec![RecordedCall {
                    call: ToolCall {
                        provider_id: ProviderCallId::parse("a").unwrap(),
                        name: "lookup".into(),
                        arguments: arguments.into(),
                    },
                    outcome: outcome.map(|text| ToolOutcome::Succeeded(text.into())),
                }])
                .unwrap(),
                continuation: continuation.map(|data| Continuation {
                    format: "anthropic:m".into(),
                    data: data.into(),
                }),
            }),
        ];
        let tool = ToolDescription {
            name: "lookup",
            description: "fixture",
            schema,
        };
        let error = model.turn(&history, &[&tool]).unwrap_err();
        if let Some(cause) = cause {
            assert_eq!(error, ModelError::InvalidHistory(cause));
            assert_eq!(
                error.to_string(),
                format!("recorded conversation cannot be sent to the model: {cause}")
            );
        } else {
            assert_eq!(error, ModelError::InvalidTool);
            assert_eq!(
                error.to_string(),
                "tool description cannot be sent to the model"
            );
        }
        assert!(!error.is_retryable());
        assert!(!format!("{error} {error:?}").contains(LEAK));
    }
    assert_eq!(connections(&listener), 0);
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
fn status_errors_ignore_oversized_or_incomplete_bodies() {
    for (status, model_error, post_error) in [
        (429, ModelError::RateLimited, ChannelError::RateLimited),
        (
            503,
            ModelError::Unavailable { status: 503 },
            ChannelError::Status(503),
        ),
    ] {
        let body = oversized(json!({}));
        assert_eq!(ask(status, body.clone()), Err(model_error));
        assert_eq!(post_at(respond(status, body)), Err(post_error));
    }
    // A peer never completes the advertised body. Close it once the adapter returns,
    // or when the read deadline fires on the unfixed adapter.
    for model_request in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Url::http(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (done, finished) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                let mut length = 0;
                while reader.read_line(&mut line).unwrap() > 2 {
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                        length = n.trim().parse().unwrap();
                    }
                    line.clear();
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                write!(stream, "HTTP/1.1 401 X\r\ncontent-length: 10\r\n\r\n").unwrap();
                let _ = finished.recv_timeout(Duration::from_secs(2));
            });
            let model_result = model_request.then(|| ask_at(api.clone()));
            let post_result = (!model_request).then(|| post_at(api));
            let _ = done.send(());
            if let Some(result) = model_result {
                assert_eq!(result, Err(ModelError::Authentication));
            }
            if let Some(result) = post_result {
                assert_eq!(result, Err(ChannelError::Status(401)));
            }
        });
    }
}

#[test]
fn redirects_are_not_followed() {
    let (elsewhere, location) = untouched();
    for status in [302, 303] {
        let redirect = || {
            respond_with(
                status,
                format!("location: {location}/\r\n"),
                LEAK.to_owned(),
            )
        };
        assert_eq!(ask_at(redirect()), Err(ModelError::InvalidResponse));
        assert_eq!(post_at(redirect()), Err(ChannelError::Status(status)));
    }
    assert_eq!(connections(&elsewhere), 0, "a redirect was followed");
}

/// Set in the child process `the_environment_proxy_is_never_used` starts.
const PROXY_CHILD: &str = "HEX_TEST_PROXY_CHILD";

/// Proxy variables are set only in a child process, so no other test sees them.
#[test]
fn the_environment_proxy_is_never_used() {
    if std::env::var_os(PROXY_CHILD).is_some() {
        assert!(
            matches!(ask(200, turn("end_turn", "fine")), Ok(Turn::Answer { text, .. }) if text.as_str() == "fine")
        );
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
    let refusals = [
        "invalid_auth",
        "not_authed",
        "account_inactive",
        "token_revoked",
        "token_expired",
        "missing_scope",
        "not_allowed_token_type",
        "invalid_arguments",
        "channel_not_found",
        "not_in_channel",
        "is_archived",
        "msg_too_long",
        "no_text",
        "method_not_supported_for_channel_type",
        "ratelimited",
        "request_timeout",
    ]
    .map(|label| {
        (
            200,
            format!(r#"{{"ok":false,"error":"{label}"}}"#),
            ChannelError::Refused(label),
        )
    });
    for (status, body, want) in refusals.into_iter().chain([
        (
            200,
            format!(r#"{{"ok":false,"error":"{LEAK}"}}"#),
            ChannelError::Failed("unknown"),
        ),
        (
            200,
            r#"{"ok":false,"error":"private_message_canary"}"#.to_owned(),
            ChannelError::Failed("unknown"),
        ),
        (
            200,
            r#"{"ok":false}"#.to_owned(),
            ChannelError::Failed("unknown"),
        ),
        (
            200,
            r#"{"ok":false,"error":"internal_error"}"#.to_owned(),
            ChannelError::Failed("internal_error"),
        ),
        (
            200,
            r#"{"ok":false,"error":"fatal_error"}"#.to_owned(),
            ChannelError::Failed("fatal_error"),
        ),
        (
            200,
            r#"{"ok":false,"error":"service_unavailable"}"#.to_owned(),
            ChannelError::Failed("service_unavailable"),
        ),
        (429, LEAK.to_owned(), ChannelError::RateLimited),
        (503, LEAK.to_owned(), ChannelError::Status(503)),
        (200, LEAK.to_owned(), ChannelError::InvalidResponse),
    ]) {
        let got = post(status, &body).unwrap_err();
        assert_eq!(got, want);
        assert!(!format!("{got} {got:?}").contains(LEAK));
        assert!(!format!("{got} {got:?}").contains("canary"));
    }
    assert_eq!(post_at(closed()), Err(ChannelError::Transport));
}
