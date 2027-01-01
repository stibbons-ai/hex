//! Kill the real service at each model/tool/post boundary and resume on the same state.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hex_adapters::conversations::SqliteConversationStore;
use hex_adapters::http::{Url, agent, post_json};
use hex_application::{ChatRequest, Tool, ToolDescription, ToolOutcome, ToolUnavailable};
use hex_domain::{
    ChatAdapter, ChatId, Conversation, MessageId, MessageText, MessageTs, ToolCallId,
};
use rusqlite::Connection;
use serde_json::{Value, json};

#[path = "support/assistant_peer.rs"]
pub mod assistant_peer;
use assistant_peer::slack::{DM, TEAM, TOKENS, USER};
use assistant_peer::{CANARY, Home, HttpPeer, Model, Seen, Service, Typing, WsPeer, assert_clean};

const CONFIG: &str = "HEX_TEST_CHAT_CONFIG";
const OWNER: &str = "HEX_TEST_TOOL_OWNER";
const DUPLICATE_TOOL: &str = "HEX_TEST_DUPLICATE_CHAT_TOOL";
const TOOL: &str = "/verify/tool";
const MODEL: &str = "/v1/messages";
const POST: &str = "/api/chat.postMessage";
const ROOT: &str = "100.000100";
const ARGUMENT: &str = "CANARY-tool-argument";
const OUTCOME: &str = "CANARY-tool-outcome";
const THINKING: &str = "CANARY-thinking";
const SIGNATURE: &str = "CANARY-signature";

struct VerificationTool(Url);

impl Tool for VerificationTool {
    fn description(&self) -> &ToolDescription {
        static DESCRIPTION: ToolDescription = ToolDescription {
            name: "verification",
            description: "Write one synthetic effect",
            schema: r#"{"type":"object"}"#,
        };
        &DESCRIPTION
    }

    fn run(&self, id: ToolCallId, arguments: &str) -> Result<ToolOutcome, ToolUnavailable> {
        let arguments: Value = serde_json::from_str(arguments).map_err(|_| ToolUnavailable)?;
        let (status, body) = post_json(
            &agent(None, Duration::from_secs(8)),
            &self.0.join("verify/tool"),
            &[],
            &json!({"id":id,"arguments":arguments}),
        )
        .map_err(|_| ToolUnavailable)?;
        if status == 418 {
            panic!("CANARY-tool-panic");
        }
        if status != 200 {
            return Err(ToolUnavailable);
        }
        let text = serde_json::from_slice::<String>(&body).map_err(|_| ToolUnavailable)?;
        Ok(ToolOutcome::Failed(text))
    }
}

#[test]
fn verification_service() {
    let Some(config) = std::env::var_os(CONFIG) else {
        return;
    };
    let tool = VerificationTool(Url::http(&std::env::var(OWNER).unwrap()).unwrap());
    let config = Path::new(&config);
    let code = if std::env::var_os(DUPLICATE_TOOL).is_some() {
        let duplicate = VerificationTool(tool.0.clone());
        hex_server::run(config, None, &[&tool, &duplicate])
    } else {
        hex_server::run(config, None, &[&tool])
    };
    std::process::exit(i32::from(code != std::process::ExitCode::SUCCESS));
}

fn verification_command(config: &Path, port: u16) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "verification_service", "--nocapture"])
        .env(CONFIG, config)
        .env(OWNER, format!("http://127.0.0.1:{port}"))
        .env_remove(DUPLICATE_TOOL);
    command
}

fn start(home: &Home, config: &Path, port: u16) -> Service {
    home.spawn_with(verification_command(config, port), &TOKENS)
}

#[test]
fn duplicate_tools_stop_startup_without_touching_pending_work() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let store = SqliteConversationStore::open(&home.state()).unwrap();
    let root = MessageTs::parse(ROOT).unwrap();
    assert!(
        store
            .accept(&ChatRequest {
                ts: root.clone(),
                conversation: Conversation {
                    adapter: ChatAdapter::new("slack"),
                    workspace: ChatId::parse(TEAM).unwrap(),
                    channel: ChatId::parse(DM).unwrap(),
                    root,
                },
                text: MessageText::parse("QUESTION-pending").unwrap(),
            })
            .unwrap()
    );
    drop(store);
    let db = home.state().join("conversations.sqlite");
    let message_row = || {
        Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT json_array(position, hex(id), hex(conversation), question, state, attempts, failed)
                 FROM messages",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    let before = message_row();

    let mut command = verification_command(&config, peer.port);
    command.env(DUPLICATE_TOOL, "1");
    assert_eq!(home.spawn_with(command, &TOKENS).exit_code(), Some(1));

    let stderr = home.stderr();
    assert_eq!(
        stderr.lines().collect::<Vec<_>>(),
        ["hex-server: assistant: duplicate tool name: verification"]
    );
    assert!(peer.no_requests());
    assert_eq!(message_row(), before);
}

#[test]
fn a_panicking_tool_recovers_and_releases_the_next_question() {
    let ws = WsPeer::start();
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let attempted = attempts.clone();
    let peer = HttpPeer::scripted(ws.port, move |request| match request.path.as_str() {
        MODEL
            if request.body["messages"].as_array().unwrap().last().unwrap()["content"]
                == "QUESTION-first" =>
        {
            Some((
                200,
                json!({"stop_reason":"tool_use","content":[
                    {"type":"tool_use","id":"p","name":"verification","input":{}}
                ]}),
            ))
        }
        TOOL => {
            let mut attempted = attempted.lock().unwrap();
            attempted.push(Instant::now());
            if attempted.len() == 1 {
                Some((418, Value::Null))
            } else {
                Some((200, json!(OUTCOME)))
            }
        }
        _ => None,
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let service = start(&home, &config, peer.port);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-first", ROOT, None);
    peer.wait_for(TOOL, 1);
    slack.dm(USER, "QUESTION-next", "100.000200", Some(ROOT));

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let log = home.stderr();
        assert!(!log.contains("CANARY-tool-panic"), "{log}");
        if log.contains("assistant: step panicked") {
            break;
        }
        assert!(Instant::now() < deadline, "{log}");
        std::thread::sleep(Duration::from_millis(10));
    }
    let posts = peer.wait_for_within(POST, 2, Duration::from_secs(40));
    assert!(posts.iter().all(|post| post.body["thread_ts"] == ROOT));
    assert_eq!(
        posts[0].body["text"],
        "ANSWER-1 from the model: &lt;!here&gt; &amp; co"
    );
    assert_eq!(
        posts[1].body["text"],
        "ANSWER-2 from the model: &lt;!here&gt; &amp; co"
    );
    let requests = peer.seen(MODEL);
    let messages = requests.last().unwrap().body["messages"]
        .as_array()
        .unwrap();
    assert_eq!(messages.last().unwrap()["content"], "QUESTION-next");
    let tools = peer.seen(TOOL);
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].body["id"], tools[1].body["id"]);
    let attempts = attempts.lock().unwrap();
    let elapsed = attempts[1].duration_since(attempts[0]);
    assert!(
        elapsed >= Duration::from_secs(30),
        "tool retried after {elapsed:?}, before the 30-second panic recovery delay"
    );
    service.stop();
    assert_clean(&home.stderr());
}

#[test]
fn a_held_tool_does_not_delay_another_conversation() {
    let ws = WsPeer::start();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    let (hold_result, held) = std::sync::mpsc::channel();
    let peer = HttpPeer::scripted(ws.port, move |request| match request.path.as_str() {
        MODEL
            if request.body["messages"].as_array().unwrap().last().unwrap()["content"]
                == "QUESTION-held tool" =>
        {
            Some((
                200,
                json!({"stop_reason":"tool_use","content":[
                    {"type":"tool_use","id":"p","name":"verification","input":{}}
                ]}),
            ))
        }
        TOOL => {
            let result = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            let _ = hold_result.send(result);
            Some((200, json!(OUTCOME)))
        }
        _ => None,
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let service = start(&home, &config, peer.port);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-held tool", ROOT, None);
    peer.wait_for(TOOL, 1);
    slack.dm(USER, "QUESTION-independent", "200.000100", None);
    let posts = peer.wait_for_within(POST, 1, Duration::from_secs(4));
    release.send(()).unwrap();
    held.recv_timeout(Duration::from_secs(10))
        .expect("held tool handler must report how it resumed")
        .expect("held tool handler must be deliberately released");
    assert_eq!(posts[0].body["thread_ts"], "200.000100");
    assert_eq!(
        posts[0].body["text"],
        "ANSWER-1 from the model: &lt;!here&gt; &amp; co"
    );
    let posts = peer.wait_for(POST, 2);
    assert_eq!(posts[1].body["thread_ts"], ROOT);
    assert_eq!(
        posts[1].body["text"],
        "ANSWER-2 from the model: &lt;!here&gt; &amp; co"
    );
    service.stop();
    assert_eq!(peer.seen(TOOL).len(), 1);
    assert_clean(&home.stderr());
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cut {
    FirstModel,
    BeforeEffect,
    AfterEffect,
    OutcomeRecorded,
    AnswerRecorded,
}

#[derive(Default)]
struct OwnerState {
    reached: bool,
    released: bool,
    hold_expired: bool,
    calls: Vec<ToolCallId>,
    effects: Vec<ToolCallId>,
}

#[derive(Default)]
struct Script {
    state: Mutex<OwnerState>,
    changed: Condvar,
}

impl Script {
    /// Pause a peer after latching the verification barrier. Never hold the owner lock while paused.
    fn cut(&self, wanted: Cut, stage: Cut) -> bool {
        let mut state = self.state.lock().unwrap();
        if wanted != stage || state.released {
            return false;
        }
        state.reached = true;
        self.changed.notify_all();
        let (mut state, timeout) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(7), |s| !s.released)
            .unwrap();
        state.hold_expired |= timeout.timed_out();
        true
    }

    fn reply(&self, cut: Cut, request: &Seen) -> Option<(u16, Value)> {
        match request.path.as_str() {
            MODEL => {
                let content =
                    &request.body["messages"].as_array().unwrap().last().unwrap()["content"];
                if content.is_string() {
                    self.cut(cut, Cut::FirstModel);
                    Some((
                        200,
                        json!({"stop_reason":"tool_use","content":[
                            {"type":"thinking","thinking":THINKING,"signature":SIGNATURE},
                            {"type":"tool_use","id":"provider-1","name":"verification","input":{"secret":ARGUMENT}},
                        ]}),
                    ))
                } else {
                    self.cut(cut, Cut::OutcomeRecorded);
                    Some((
                        200,
                        json!({"stop_reason":"end_turn","content":[{"type":"text","text":"ANSWER-fixture"}]}),
                    ))
                }
            }
            TOOL => {
                let id = request.body["id"].as_str().unwrap().parse().unwrap();
                self.state.lock().unwrap().calls.push(id);
                if self.cut(cut, Cut::BeforeEffect) {
                    return Some((503, Value::Null));
                }
                {
                    let mut state = self.state.lock().unwrap();
                    if !state.effects.contains(&id) {
                        state.effects.push(id);
                    }
                }
                self.cut(cut, Cut::AfterEffect);
                Some((200, json!(OUTCOME)))
            }
            POST => {
                self.cut(cut, Cut::AnswerRecorded);
                Some((200, json!({"ok":true,"ts":"2.000001"})))
            }
            _ => None,
        }
    }

    fn at_cut(&self) {
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |s| !s.reached)
            .unwrap();
        assert!(state.reached, "verification peer never reached the cut");
    }

    fn release(&self) {
        self.state.lock().unwrap().released = true;
        self.changed.notify_all();
    }
}

fn tool_id() -> ToolCallId {
    let root = MessageTs::parse(ROOT).unwrap();
    let conversation = Conversation {
        adapter: ChatAdapter::new("slack"),
        workspace: ChatId::parse(TEAM).unwrap(),
        channel: ChatId::parse(DM).unwrap(),
        root: root.clone(),
    };
    ToolCallId::derive(MessageId::derive(&conversation, &root), 0, 0)
}

fn counts(peer: &HttpPeer, script: &Script, id: ToolCallId) -> [usize; 4] {
    let state = script.state.lock().unwrap();
    assert!(
        state
            .calls
            .iter()
            .chain(&state.effects)
            .all(|call| *call == id)
    );
    [
        peer.seen(MODEL).len(),
        state.calls.len(),
        state.effects.len(),
        peer.seen(POST).len(),
    ]
}

#[test]
fn sigkill_resumes_the_first_unrecorded_step_and_reuses_tool_identity() {
    for (cut, before, after) in [
        (Cut::FirstModel, [1, 0, 0, 0], [3, 1, 1, 1]),
        (Cut::BeforeEffect, [1, 1, 0, 0], [2, 2, 1, 1]),
        (Cut::AfterEffect, [1, 1, 1, 0], [2, 2, 1, 1]),
        (Cut::OutcomeRecorded, [2, 1, 1, 0], [3, 1, 1, 1]),
        (Cut::AnswerRecorded, [2, 1, 1, 1], [2, 1, 1, 2]),
    ] {
        let ws = WsPeer::start();
        let script = Arc::new(Script::default());
        let server_script = script.clone();
        let http = HttpPeer::scripted(ws.port, move |request| server_script.reply(cut, request));
        let home = Home::default();
        let config = home.configure(http.port, |c| c);
        let id = tool_id();
        let service = start(&home, &config, http.port);
        let mut slack = ws.next();
        slack.dm(USER, "QUESTION-crash", ROOT, None);
        script.at_cut();
        service.kill();
        assert!(
            !script.state.lock().unwrap().hold_expired,
            "{cut:?}: verification peer hold expired before the controller checked the cut"
        );
        let observed_before = counts(&http, &script, id);
        assert_eq!(observed_before, before, "{cut:?} before restart");
        assert_private(&home);
        script.release();

        let service = start(&home, &config, http.port);
        let posts = http.wait_for(POST, after[3]);
        service.stop();
        let observed_after = counts(&http, &script, id);
        assert_eq!(observed_after, after, "{cut:?} after restart");
        assert_private(&home);
        assert!(posts.iter().all(
            |post| post.body == json!({"channel":DM,"thread_ts":ROOT,"text":"ANSWER-fixture"})
        ));
        assert!(
            http.seen(TOOL)
                .iter()
                .all(|call| call.body["arguments"] == json!({"secret":ARGUMENT}))
        );
        let requests = http.seen(MODEL);
        assert_eq!(
            requests[0].body["tools"],
            json!([{"name":"verification","description":"Write one synthetic effect","input_schema":{"type":"object"}}])
        );
        if cut == Cut::FirstModel {
            assert_eq!(requests[0].body, requests[1].body);
        }
        if cut == Cut::OutcomeRecorded {
            assert_eq!(requests[1].body, requests[2].body);
        }
        let exchange = &requests.last().unwrap().body;
        assert_eq!(
            exchange["messages"][1]["content"][0],
            json!({"type":"thinking","thinking":THINKING,"signature":SIGNATURE})
        );
        assert_eq!(
            exchange["messages"][2],
            json!({"role":"user","content":[
                {"type":"tool_result","tool_use_id":"provider-1","content":OUTCOME,"is_error":true}
            ]})
        );
        println!("{cut:?}: {observed_before:?} -> {observed_after:?}; stable effect {id}");
        if cut == Cut::OutcomeRecorded {
            println!("Observed tool exchange: {exchange}");
        }
    }
}

#[test]
fn four_interrupted_attempts_leave_no_fifth_model_request() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    peer.set(Typing::Unsupported, Model::Stalled);

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-uncertain", ROOT, None);
    peer.wait_for(MODEL, 1);
    service.kill();
    assert_private(&home);
    for count in 2..=4 {
        let service = home.spawn(&config, &TOKENS);
        peer.wait_for(MODEL, count);
        service.kill();
        assert_private(&home);
    }
    assert!(peer.seen(POST).is_empty());

    peer.set(Typing::Unsupported, Model::Answers);
    let service = home.spawn(&config, &TOKENS);
    let posts = peer.wait_for(POST, 1);
    service.stop();
    assert_eq!(peer.seen(MODEL).len(), 4);
    assert_eq!(
        posts[0].body,
        json!({"channel":DM,"thread_ts":ROOT,"text":hex_application::FAILURE_REPLY})
    );
    assert_private(&home);
}

fn assert_private(home: &Home) {
    let log = home.stderr();
    assert_clean(&log);
    for text in [CANARY, ARGUMENT, OUTCOME, THINKING, SIGNATURE, "provider-1"] {
        assert!(
            !log.contains(text),
            "assistant log leaked synthetic content"
        );
    }
}
