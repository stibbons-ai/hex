//! Crash walkthrough: one Conversation asks to retry a failed Run. The worker and
//! restate-server are SIGKILLed at one cut around the mutating `retry_workflow` call, then
//! restarted against the same state. Observed independently of the engine: the model peer's
//! requests, every committed call at the effect owner, and the Runs it created.
//!
//! Run serially (`--test-threads=1`); each test starts its own server.

mod support;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use durable_tool_replay::application::{ConversationId, OperationId, RetryRun, RunId};
use durable_tool_replay::halt::Halt;
use durable_tool_replay::run_store::{CallRow, RunRow, snapshot};
use serde_json::{Value, json};
use support::{ModelPeer, Process, Server, eventually, evidence, free_port, scratch};

const FAILED: &str = "run_0190c6a2-5d1e-7c3a-9b0e-4f6a2d8c1e01";
const CONVERSATION: &str = "cnv_0190c6a2-5d1e-7c3a-9b0e-4f6a2d8c1e02";
const CALL_ID: &str = "toolu_retry_1";
const SIGNATURE: &str = "sig-turn-1";

fn assistant_turns(request: &Value) -> usize {
    request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|m| m["role"] == "assistant")
        .count()
}

/// The text of the `tool_result` block for `CALL_ID` in a request, and its error flag.
fn tool_result(request: &Value) -> Option<(String, bool)> {
    let block = request["messages"]
        .as_array()?
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == CALL_ID)?;
    let text = match &block["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
        _ => return None,
    };
    Some((text, block["is_error"].as_bool().unwrap_or(false)))
}

/// Turn 1: signed thinking, text and one `retry_workflow` call. Later: echo the tool result.
fn script(request: &Value) -> Value {
    match assistant_turns(request) {
        0 => json!({
            "content": [
                {"type": "thinking", "thinking": "The user asked to retry it.", "signature": SIGNATURE},
                {"type": "text", "text": "Retrying the failed Run."},
                {"type": "tool_use", "id": CALL_ID, "name": "retry_workflow", "input": {"run_id": FAILED}}
            ],
            "stop_reason": "tool_use"
        }),
        _ => {
            let (text, _) = tool_result(request).unwrap_or_default();
            json!({
                "content": [{"type": "text", "text": format!("Retried: {text}")}],
                "stop_reason": "end_turn"
            })
        }
    }
}

struct Observed {
    requests: Vec<Value>,
    runs: Vec<RunRow>,
    calls: Vec<CallRow>,
}

fn observe(peer: &ModelPeer, db: &Path) -> Observed {
    let (runs, calls) = snapshot(db).expect("harness: read control store");
    Observed {
        requests: peer.requests(),
        runs,
        calls,
    }
}

fn record(dir: &Path, label: &str, seen: &Observed) {
    let turns: Vec<usize> = seen.requests.iter().map(assistant_turns).collect();
    evidence(
        dir,
        format_args!(
            "{label}: model requests by assistant turns {turns:?}; runs {:?}; calls {:?}",
            seen.runs, seen.calls
        ),
    );
}

fn worker(
    dir: &Path,
    n: usize,
    port: u16,
    db: &Path,
    peer: &ModelPeer,
    halt: Option<Halt>,
    env: &[(&str, &str)],
) -> Process {
    let mut command = Command::new(env!("CARGO_BIN_EXE_conversation-restate"));
    command
        .envs(env.iter().copied())
        .arg("worker")
        .args(["--listen", &format!("127.0.0.1:{port}")])
        .args(["--db", db.to_str().unwrap()])
        .args(["--model-url", &peer.url]);
    if let Some(halt) = halt {
        command.args(["--halt", halt.name()]);
    }
    let mut process = Process::spawn(&format!("worker-{n}"), &mut command, dir);
    process.wait_line("READY", Duration::from_secs(30));
    process
}

fn seed(db: &Path) {
    let seeded = Command::new(env!("CARGO_BIN_EXE_conversation-restate"))
        .args([
            "seed",
            "--db",
            db.to_str().unwrap(),
            "--run",
            FAILED,
            "--work",
            "filing doc-1",
        ])
        .status()
        .expect("harness: seed");
    assert!(seeded.success(), "harness: seed exited {seeded}");
}

/// Runs the Conversation to the cut, kills worker and server, restarts both and waits for
/// the answer. Returns what was observed at the kill and after recovery, and the answer.
fn crash_at(halt: Halt) -> (Observed, Observed, String) {
    let dir = scratch(halt.name());
    let db = dir.join("control.db");
    seed(&db);
    let peer = ModelPeer::start(script);
    let mut server = Server::new(&dir);
    server.start();
    let port = free_port();
    let mut first = worker(&dir, 1, port, &db, &peer, Some(halt), &[]);
    server.register(port);
    server.start_conversation(
        CONVERSATION,
        &json!({"id": CONVERSATION, "prompt": format!("Please retry {FAILED}.")}),
    );

    first.wait_line(&format!("HALT {}", halt.name()), Duration::from_secs(60));
    first.kill();
    server.kill();
    let at_kill = observe(&peer, &db);
    record(&dir, "at kill", &at_kill);

    server.start();
    let mut second = worker(&dir, 2, port, &db, &peer, None, &[]);
    let answer = eventually("Conversation answer", Duration::from_secs(60), || {
        server.output(CONVERSATION)
    })
    .unwrap_or_else(|e| panic!("engine: Conversation failed: {e}"));
    let recovered = observe(&peer, &db);
    record(&dir, "recovered", &recovered);
    evidence(&dir, format_args!("answer: {answer}"));
    evidence(&dir, format_args!("worker-2 stdout: {:?}", second.lines()));
    evidence(
        &dir,
        format_args!(
            "journal: {}",
            server.query(&format!(
                "SELECT j.index, j.entry_type, j.name FROM sys_journal j JOIN sys_invocation i ON j.id = i.id \
                 WHERE i.target_service_key = '{CONVERSATION}' ORDER BY j.index"
            ))
        ),
    );
    let answer = answer
        .as_str()
        .expect("engine: answer is a JSON string")
        .to_owned();
    (at_kill, recovered, answer)
}

/// What every cut must end with: one retry Run for the operation, the first model turn
/// reused with its continuation, the tool result fed back, and the answer.
fn assert_recovered(seen: &Observed, answer: &str) -> RunRow {
    let failed: RunId = FAILED.parse().unwrap();
    let conversation: ConversationId = CONVERSATION.parse().unwrap();
    assert_eq!(
        seen.runs.len(),
        2,
        "engine: exactly one retry Run, got {:?}",
        seen.runs
    );
    let retry = seen.runs[1].clone();
    assert_eq!(
        (
            retry.attempt,
            retry.retry_of,
            retry.operation,
            retry.status.as_str()
        ),
        (
            2,
            Some(failed),
            Some(OperationId::of_call(conversation, CALL_ID)),
            "pending"
        ),
        "engine: retry Run"
    );
    assert!(
        seen.calls
            .iter()
            .all(|c| c.retry == Some(retry.id) && c.failed == failed),
        "engine: every call answered with the one retry Run: {:?}",
        seen.calls
    );

    let turns: Vec<usize> = seen.requests.iter().map(assistant_turns).collect();
    assert_eq!(
        turns,
        [0, 1],
        "engine: the recorded first turn was regenerated or the answer re-asked"
    );
    let replayed = &seen.requests[1];
    let assistant = replayed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert_eq!(
        assistant["content"],
        json!([
            {"type": "thinking", "thinking": "The user asked to retry it.", "signature": SIGNATURE},
            {"type": "text", "text": "Retrying the failed Run."},
            {"type": "tool_use", "id": CALL_ID, "name": "retry_workflow", "input": {"run_id": FAILED}}
        ]),
        "engine: recorded turn and continuation replayed as received"
    );
    let expected = serde_json::to_string(&RetryRun {
        failed,
        retry: retry.id,
        attempt: 2,
    })
    .unwrap();
    assert_eq!(
        tool_result(replayed),
        Some((expected.clone(), false)),
        "engine: tool result"
    );
    assert_eq!(answer, format!("Retried: {expected}"), "engine: answer");
    retry
}

/// The operation identity is bound to the workflow key, so a Conversation whose ID differs
/// from it must fail before any model or tool step.
#[test]
fn a_conversation_id_other_than_the_workflow_key_is_refused() {
    let dir = scratch("key-mismatch");
    let db = dir.join("control.db");
    seed(&db);
    let peer = ModelPeer::start(script);
    let mut server = Server::new(&dir);
    server.start();
    let port = free_port();
    let _worker = worker(&dir, 1, port, &db, &peer, None, &[]);
    server.register(port);
    let other = "cnv_0190c6a2-5d1e-7c3a-9b0e-4f6a2d8c1e03";
    server.start_conversation(
        CONVERSATION,
        &json!({"id": other, "prompt": format!("Please retry {FAILED}.")}),
    );
    let outcome = eventually("Conversation outcome", Duration::from_secs(60), || {
        server.output(CONVERSATION)
    });
    let seen = observe(&peer, &db);
    record(&dir, "refused", &seen);
    assert_eq!(
        outcome,
        Err("Conversation ID differs from the workflow key".into()),
        "engine: terminal refusal"
    );
    assert!(
        seen.requests.is_empty() && seen.calls.is_empty() && seen.runs.len() == 1,
        "engine: model or effect activity on a refused Conversation"
    );
}

/// A provider that reuses a recorded call id in a later turn (per-turn ids such as `call_0`):
/// #82's model adapter refuses the turn as `Permanent(InvalidOutput)` before it is recorded,
/// so the Conversation fails terminally and the owner sees no second call.
#[test]
fn a_call_id_reused_in_the_next_turn_fails_the_conversation() {
    let dir = scratch("reused-call-id");
    let db = dir.join("control.db");
    seed(&db);
    let peer = ModelPeer::start(|_: &Value| {
        json!({
            "content": [
                {"type": "tool_use", "id": CALL_ID, "name": "retry_workflow", "input": {"run_id": FAILED}}
            ],
            "stop_reason": "tool_use"
        })
    });
    let mut server = Server::new(&dir);
    server.start();
    let port = free_port();
    let _worker = worker(&dir, 1, port, &db, &peer, None, &[]);
    server.register(port);
    server.start_conversation(
        CONVERSATION,
        &json!({"id": CONVERSATION, "prompt": format!("Please retry {FAILED}.")}),
    );
    let outcome = eventually("Conversation outcome", Duration::from_secs(60), || {
        server.output(CONVERSATION)
    });
    let seen = observe(&peer, &db);
    record(&dir, "reused call id", &seen);
    assert_eq!(
        outcome,
        Err("permanent model failure: InvalidOutput".into()),
        "engine: terminal invalid output"
    );
    let turns: Vec<usize> = seen.requests.iter().map(assistant_turns).collect();
    assert_eq!(turns, [0, 1], "engine: the refused turn was re-asked");
    assert_eq!(
        (seen.calls.len(), seen.runs.len()),
        (1, 2),
        "engine: a second owner call or retry Run: {:?} {:?}",
        seen.calls,
        seen.runs
    );
}

/// Model traffic stays on the configured loopback peer. The worker's environment names
/// `escape` as proxy for every scheme and sets CGI mode (which turns proxy rules off); the peer
/// answers every request with a redirect to `escape` under a host name and `scheme`. `escape`
/// stands in for an external origin without external traffic: if it sees a request, a proxy or
/// a redirect escaped. Each of the 5 `ctx.run` attempts reaches the peer directly once.
fn model_traffic_stays_on_loopback(scheme: &str) {
    let dir = scratch(&format!("loopback-transport-{scheme}"));
    let db = dir.join("control.db");
    seed(&db);
    let escape = ModelPeer::start(script);
    let elsewhere = escape
        .url
        .replace("http://127.0.0.1", &format!("{scheme}://localhost"))
        + "/v1/messages";
    let peer = ModelPeer::start(move |_: &Value| json!({ "redirect": elsewhere }));
    let mut server = Server::new(&dir);
    server.start();
    let port = free_port();
    let hostile = [
        ("HTTP_PROXY", escape.url.as_str()),
        ("HTTPS_PROXY", escape.url.as_str()),
        ("ALL_PROXY", escape.url.as_str()),
        ("NO_PROXY", ""),
        ("REQUEST_METHOD", "POST"),
    ];
    let _worker = worker(&dir, 1, port, &db, &peer, None, &hostile);
    server.register(port);
    server.start_conversation(
        CONVERSATION,
        &json!({"id": CONVERSATION, "prompt": format!("Please retry {FAILED}.")}),
    );
    let outcome = eventually("Conversation outcome", Duration::from_secs(60), || {
        server.output(CONVERSATION)
    });
    let seen = observe(&peer, &db);
    record(&dir, "redirected", &seen);
    evidence(
        &dir,
        format_args!("escape: {} requests", escape.requests().len()),
    );
    assert!(outcome.is_err(), "engine: answered via {outcome:?}");
    assert_eq!(
        seen.requests.len(),
        5,
        "engine: the loopback peer was not reached directly once per retry attempt"
    );
    assert!(
        escape.requests().is_empty(),
        "engine: model traffic escaped via proxy or redirect"
    );
    assert!(
        seen.calls.is_empty() && seen.runs.len() == 1,
        "engine: effect without a model turn"
    );
}

#[test]
fn model_traffic_ignores_proxies_and_does_not_follow_http_redirects_off_loopback_ips() {
    model_traffic_stays_on_loopback("http");
}

#[test]
fn model_traffic_ignores_proxies_and_does_not_follow_https_redirects_off_loopback_ips() {
    model_traffic_stays_on_loopback("https");
}

#[test]
fn kill_before_the_effect_runs_the_tool_once() {
    let (at_kill, recovered, answer) = crash_at(Halt::BeforeEffect);
    assert_eq!(
        at_kill.requests.len(),
        1,
        "engine: one model request before the kill"
    );
    assert!(
        at_kill.calls.is_empty() && at_kill.runs.len() == 1,
        "engine: no effect before the kill"
    );
    assert_recovered(&recovered, &answer);
    assert_eq!(
        recovered.calls.len(),
        1,
        "engine: the tool reached the effect owner once"
    );
}

#[test]
fn kill_between_effect_and_checkpoint_reenters_with_the_same_operation() {
    let (at_kill, recovered, answer) = crash_at(Halt::AfterEffect);
    assert_eq!(
        at_kill.requests.len(),
        1,
        "engine: one model request before the kill"
    );
    assert_eq!(
        (at_kill.runs.len(), at_kill.calls.len()),
        (2, 1),
        "engine: effect committed before the kill"
    );
    let retry = assert_recovered(&recovered, &answer);
    assert_eq!(
        at_kill.runs[1], retry,
        "engine: the committed retry Run is the one returned"
    );
    // The unrecorded call ran again with the same identity; the effect owner deduplicated it.
    assert_eq!(
        recovered.calls.len(),
        2,
        "engine: gap re-entry reached the effect owner"
    );
    assert_eq!(recovered.calls[0].operation, recovered.calls[1].operation);
}

#[test]
fn kill_after_the_checkpoint_reuses_the_recorded_tool_result() {
    let (at_kill, recovered, answer) = crash_at(Halt::AfterCheckpoint);
    assert_eq!(
        at_kill.requests.len(),
        1,
        "engine: no answer requested before the kill"
    );
    assert_eq!(
        (at_kill.runs.len(), at_kill.calls.len()),
        (2, 1),
        "engine: effect committed before the kill"
    );
    let retry = assert_recovered(&recovered, &answer);
    assert_eq!(at_kill.runs[1], retry);
    assert_eq!(
        recovered.calls.len(),
        1,
        "engine: the recorded tool call ran again"
    );
}
