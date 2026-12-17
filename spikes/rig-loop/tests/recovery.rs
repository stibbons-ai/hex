//! Crash recovery over a real process: the binary is aborted at chosen
//! checkpoints and restarted against the same state file and peer.

mod support;

use serde_json::{Value, json};
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Output};
use support::{Peer, message};

fn run(peer: &Peer, dir: &Path, halt: Option<&str>, extra: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rig-loop"));
    command
        .args(["--state", dir.join("state.json").to_str().unwrap()])
        .args(["--effects", dir.join("effects.log").to_str().unwrap()])
        .args([
            "--base-url",
            &peer.url,
            "--prompt",
            "Check alpha and note it.",
        ])
        .args(extra)
        .env_remove("RIG_LOOP_HALT");
    if let Some(halt) = halt {
        command.env("RIG_LOOP_HALT", halt);
    }
    command.output().unwrap()
}

/// The process died of SIGABRT, as `RIG_LOOP_HALT` makes it.
fn aborted(output: Output) -> bool {
    let died = output.status.signal() == Some(6);
    if !died {
        eprintln!(
            "{:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    died
}

fn effects(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("effects.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.split(' ').take(2).collect::<Vec<_>>().join(" "))
        .collect()
}

fn assistant_turns(request: &Value) -> usize {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .count()
}

/// Answers by how far the Conversation in the request is, so a repeated
/// request would show up as a duplicate in the recorded traffic.
fn scripted(request: &Value) -> (u16, String) {
    match assistant_turns(request) {
        0 => message(
            json!([
                {"type": "thinking", "thinking": "plan", "signature": "sig-turn-1"},
                {"type": "text", "text": "Checking."},
                {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"key": "alpha"}},
                {"type": "tool_use", "id": "toolu_2", "name": "lookup", "input": {"key": "missing"}},
                {"type": "tool_use", "id": "toolu_3", "name": "record_note", "input": {"text": "alpha seen"}}
            ]),
            "tool_use",
        ),
        1 => message(
            json!([
                {"type": "thinking", "thinking": "again", "signature": "sig-turn-2"},
                {"type": "tool_use", "id": "toolu_4", "name": "record_note", "input": {"text": "second"}}
            ]),
            "tool_use",
        ),
        _ => message(
            json!([{"type": "text", "text": "Final: alpha=1, missing has no record."}]),
            "end_turn",
        ),
    }
}

#[test]
fn resumes_after_crashes_without_repeating_recorded_work() {
    let peer = Peer::start(scripted);
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();

    // Crash right after the first assistant turn is saved, before any tool.
    assert!(aborted(run(&peer, dir, Some("assistant:1"), &[])));
    assert_eq!(peer.requests().len(), 1);
    assert!(effects(dir).is_empty());

    // Crash after two of three ordered tool results are saved.
    assert!(aborted(run(&peer, dir, Some("result:2"), &[])));
    assert_eq!(
        peer.requests().len(),
        1,
        "recorded assistant turn must not be regenerated"
    );
    assert_eq!(effects(dir), ["toolu_1 lookup", "toolu_2 lookup"]);

    // Crash after the third tool's effect, before its result is saved.
    assert!(aborted(run(&peer, dir, Some("effect:1"), &[])));
    assert_eq!(
        effects(dir),
        ["toolu_1 lookup", "toolu_2 lookup", "toolu_3 record_note"]
    );

    let done = run(&peer, dir, None, &[]);
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&done.stdout).trim(),
        "Final: alpha=1, missing has no record."
    );
    // Only the unsaved call re-runs, with the same operation id: at least once.
    assert_eq!(
        effects(dir),
        [
            "toolu_1 lookup",
            "toolu_2 lookup",
            "toolu_3 record_note",
            "toolu_3 record_note",
            "toolu_4 record_note"
        ]
    );

    let requests = peer.requests();
    assert_eq!(
        requests.iter().map(assistant_turns).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    let second = &requests[1]["messages"];
    assert_eq!(
        second[0],
        json!({"role": "user", "content": [{"type": "text", "text": "Check alpha and note it."}]})
    );
    let replayed = &second[1]["content"];
    assert_eq!(
        replayed[0],
        json!({"type": "thinking", "thinking": "plan", "signature": "sig-turn-1"})
    );
    assert_eq!(replayed[1]["text"], "Checking.");
    let calls: Vec<_> = replayed.as_array().unwrap()[2..]
        .iter()
        .map(|b| (b["id"].clone(), b["input"].clone()))
        .collect();
    assert_eq!(
        calls,
        [
            (json!("toolu_1"), json!({"key": "alpha"})),
            (json!("toolu_2"), json!({"key": "missing"})),
            (json!("toolu_3"), json!({"text": "alpha seen"}))
        ]
    );
    let results: Vec<_> = second[2]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["type"].clone(),
                b["tool_use_id"].clone(),
                b["is_error"].as_bool().unwrap_or(false),
                text_of(&b["content"]),
            )
        })
        .collect();
    assert_eq!(
        results,
        [
            (
                json!("tool_result"),
                json!("toolu_1"),
                false,
                "alpha=1".to_owned()
            ),
            (
                json!("tool_result"),
                json!("toolu_2"),
                true,
                "no record for this key".to_owned()
            ),
            (
                json!("tool_result"),
                json!("toolu_3"),
                false,
                "noted".to_owned()
            )
        ]
    );
    assert_eq!(second.as_array().unwrap().len(), 3);
    let third = &requests[2]["messages"];
    assert_eq!(third[3]["content"][0]["signature"], "sig-turn-2");
    assert_eq!(third[4]["content"][0]["tool_use_id"], "toolu_4");

    // A completed Conversation replays from disk: no traffic, no effects.
    let replay = run(&peer, dir, None, &[]);
    assert!(replay.status.success());
    assert_eq!(replay.stdout, done.stdout);
    assert_eq!(peer.requests().len(), 3);
    assert_eq!(effects(dir).len(), 5);
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
        _ => String::new(),
    }
}

#[test]
fn model_call_limit_bounds_a_runaway_loop_across_restarts() {
    let peer = Peer::start(|request| {
        let id = format!("toolu_{}", assistant_turns(request));
        message(
            json!([{"type": "tool_use", "id": id, "name": "lookup", "input": {"key": "alpha"}}]),
            "tool_use",
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let first = run(&peer, dir, None, &["--max-model-calls", "3"]);
    assert!(!first.status.success());
    assert_eq!(
        String::from_utf8_lossy(&first.stderr).trim(),
        "model call limit of 3 reached"
    );
    assert_eq!(peer.requests().len(), 3);
    let again = run(&peer, dir, None, &["--max-model-calls", "3"]);
    assert!(!again.status.success());
    assert_eq!(peer.requests().len(), 3, "limit counts persisted calls");
}

fn state(dir: &Path) -> Value {
    serde_json::from_slice(&fs::read(dir.join("state.json")).unwrap()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

#[test]
fn tool_infrastructure_failure_ends_the_run_and_retries_only_that_call() {
    let peer = Peer::start(|request| match assistant_turns(request) {
        0 => message(
            json!([{"type": "tool_use", "id": "toolu_x", "name": "explode", "input": {}}]),
            "tool_use",
        ),
        _ => message(json!([{"type": "text", "text": "unreachable"}]), "end_turn"),
    });
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    for attempt in 1..=2 {
        let output = run(&peer, dir, None, &[]);
        assert!(!output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim(),
            "tool infrastructure failure in explode"
        );
        assert_eq!(peer.requests().len(), 1, "never reaches the model");
        assert_eq!(effects(dir).len(), attempt);
    }
}
