//! Crash recovery over a real process: the binary is aborted at chosen
//! checkpoints and restarted against the same state file and peer.

mod support;

use rig_core::message::{AssistantContent, Reasoning};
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
    let string_arg = |name: &str| json!({"type": "object", "properties": {name: {"type": "string"}}, "required": [name]});
    for request in &requests {
        let tools: Vec<_> = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["name"].clone(), t["input_schema"].clone()))
            .collect();
        assert_eq!(
            tools,
            [
                (json!("lookup"), string_arg("key")),
                (json!("record_note"), string_arg("text")),
                (json!("explode"), json!({"type": "object"}))
            ]
        );
    }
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
    // Request 3 re-sends turn 1 and its ordered results exactly as request 2 did.
    assert_eq!(
        third.as_array().unwrap()[..3],
        second.as_array().unwrap()[..]
    );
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
fn failed_and_truncated_turns_are_rejected_and_never_recorded() {
    let with_call = json!([
        {"type": "text", "text": "Checking."},
        {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"key": "alpha"}}
    ]);
    let truncated = json!([{"type": "text", "text": "The answer is trunc"}]);
    for (content, stop_reason, expected) in [
        (
            with_call.clone(),
            "foo",
            "permanent model failure: InvalidOutput",
        ),
        (
            with_call.clone(),
            "refusal",
            "permanent model failure: InvalidOutput",
        ),
        (
            with_call,
            "max_tokens",
            "permanent model failure: Truncated",
        ),
        (
            truncated,
            "max_tokens",
            "permanent model failure: Truncated",
        ),
    ] {
        let peer = Peer::start(move |_| message(content.clone(), stop_reason));
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for attempt in 1..=2 {
            let output = run(&peer, dir, None, &[]);
            assert!(!output.status.success());
            assert_eq!(stderr(&output), expected, "{stop_reason}");
            assert!(output.stdout.is_empty(), "{stop_reason}");
            assert_eq!(state(dir).as_array().unwrap().len(), 1, "only the prompt");
            assert!(effects(dir).is_empty());
            // Each run asks afresh from the prompt; nothing recorded is dropped.
            assert_eq!(peer.requests().len(), attempt);
            assert_eq!(assistant_turns(&peer.requests()[attempt - 1]), 0);
        }
    }
}

#[test]
fn answerless_turn_is_rejected_and_never_recorded() {
    for content in [
        json!([]),
        json!([{"type": "text", "text": "   "}]),
        json!([{"type": "thinking", "thinking": "plan", "signature": "sig-turn-1"}]),
    ] {
        let peer = Peer::start(move |_| message(content.clone(), "end_turn"));
        let dir = tempfile::tempdir().unwrap();
        let output = run(&peer, dir.path(), None, &[]);
        assert_eq!(stderr(&output), "permanent model failure: InvalidOutput");
        assert!(output.stdout.is_empty());
        assert_eq!(
            state(dir.path()).as_array().unwrap().len(),
            1,
            "only the prompt"
        );
    }
}

#[test]
fn empty_or_repeated_tool_call_ids_are_rejected_and_never_recorded() {
    let call = |id: &str, key: &str| json!({"type": "tool_use", "id": id, "name": "lookup", "input": {"key": key}});
    for content in [
        json!([call("", "a")]),
        json!([call("toolu_1", "a"), call("toolu_1", "b")]),
    ] {
        let peer = Peer::start(move |_| message(content.clone(), "tool_use"));
        let dir = tempfile::tempdir().unwrap();
        let output = run(&peer, dir.path(), None, &[]);
        assert_eq!(stderr(&output), "permanent model failure: InvalidOutput");
        assert!(effects(dir.path()).is_empty(), "no tool ran");
        assert_eq!(
            state(dir.path()).as_array().unwrap().len(),
            1,
            "only the prompt"
        );
        assert_eq!(peer.requests().len(), 1);
    }
}

/// Rig repairs these to `{}` or a partial object and flags them; running the
/// repaired call would cause an effect the model never asked for.
#[test]
fn malformed_tool_arguments_are_rejected_before_any_effect() {
    for input in [json!([1]), json!("{\"key\":\"x\"} trailing")] {
        let content =
            json!([{"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": input}]);
        let peer = Peer::start(move |_| message(content.clone(), "tool_use"));
        let dir = tempfile::tempdir().unwrap();
        let output = run(&peer, dir.path(), None, &[]);
        assert_eq!(
            stderr(&output),
            "permanent model failure: InvalidOutput",
            "{input}"
        );
        assert!(effects(dir.path()).is_empty(), "no tool ran: {input}");
        assert_eq!(
            state(dir.path()).as_array().unwrap().len(),
            1,
            "only the prompt: {input}"
        );
        assert_eq!(peer.requests().len(), 1, "{input}");
    }
}

#[test]
fn provider_id_reused_from_an_earlier_turn_is_rejected_before_any_effect() {
    let call = |key: &str| json!([{"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"key": key}}]);
    let peer = Peer::start(move |request| match assistant_turns(request) {
        0 => message(call("a"), "tool_use"),
        _ => message(call("b"), "tool_use"),
    });
    let dir = tempfile::tempdir().unwrap();
    let output = run(&peer, dir.path(), None, &[]);
    assert_eq!(stderr(&output), "permanent model failure: InvalidOutput");
    assert_eq!(
        effects(dir.path()),
        ["toolu_1 lookup"],
        "only the first call"
    );
    assert_eq!(
        state(dir.path())
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].clone())
            .collect::<Vec<_>>(),
        ["user", "assistant", "tool_result"]
    );
    assert_eq!(peer.requests().len(), 2);
}

/// A state directory holding the prompt and the first scripted turn.
fn after_first_turn(peer: &Peer) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    assert!(aborted(run(peer, dir.path(), Some("assistant:1"), &[])));
    dir
}

fn insert_opaque(turn: &mut Value, item: Value) {
    turn["continuation"]["data"]["content"]
        .as_array_mut()
        .unwrap()
        .insert(1, json!({"type": "opaque", "replay": true, "item": item}));
}

fn edit_first_turn(dir: &Path, edit: impl FnOnce(&mut Value)) {
    let mut state = state(dir);
    edit(&mut state[1]);
    fs::write(dir.join("state.json"), state.to_string()).unwrap();
}

#[test]
fn continuation_disagreeing_with_neutral_fields_is_refused_before_any_effect() {
    type Tamper = fn(&mut Value);
    let tampers: [(&str, Tamper); 20] = [
        // A different valid tool: the loop would run it, the replay name the other.
        ("name", |turn| {
            turn["tool_calls"][0]["name"] = json!("record_note")
        }),
        ("arguments", |turn| {
            turn["tool_calls"][0]["arguments"] = json!({"key": "beta"})
        }),
        ("text", |turn| turn["text"] = json!("Checked already.")),
        // Swapped ids would replay each result under the other call.
        ("id", |turn| {
            let calls = turn["tool_calls"].as_array_mut().unwrap();
            let first = calls[0]["id"].take();
            calls[0]["id"] = calls[1]["id"].take();
            calls[1]["id"] = first;
        }),
        ("count", |turn| {
            turn["tool_calls"].as_array_mut().unwrap().pop();
        }),
        // Rig's history adapt drops an `Error` turn with its results and
        // replays only the text of an `Aborted` one.
        ("stop_error", |turn| {
            turn["continuation"]["data"]["stop"] = json!({"error": "x"})
        }),
        ("stop_aborted", |turn| {
            turn["continuation"]["data"]["stop"] = json!({"aborted": "x"})
        }),
        // Agreement alone compares the two copies with each other.
        ("repeated_id_in_both_copies", |turn| {
            rename_id(turn, "toolu_2", "toolu_1")
        }),
        // A valid Rig user message: the variant check refuses it, not decoding.
        ("not_assistant", |turn| {
            turn["continuation"]["data"] = json!({
                "role": "user",
                "content": [{"type": "text", "text": "Checking."}]
            })
        }),
        // Rig sends a local id as its own `tool-N`, orphaning the stored result.
        ("local_id_in_both_copies", |turn| {
            let id = "123e4567-e89b-42d3-a456-426614174000";
            turn["tool_calls"][0]["id"] = json!(id);
            let call = &mut turn["continuation"]["data"]["content"][2];
            call["id"] = json!({"local": id});
            call["native"]["item"]["id"] = json!(id);
        }),
        // Stored reasoning and opaque items replay verbatim, so they must not
        // carry a block kind the checked fields own.
        ("reasoning_as_text", |turn| {
            turn["continuation"]["data"]["content"][0]["native"]["item"] =
                json!({"type": "text", "text": "INJECTED"})
        }),
        ("reasoning_as_tool_use", |turn| {
            turn["continuation"]["data"]["content"][0]["native"]["item"] = json!({
                "type": "tool_use", "id": "toolu_9", "name": "lookup", "input": {"key": "beta"}
            })
        }),
        // Rig replays reasoning without a current native item as unsigned text.
        ("reasoning_text_edited", |turn| {
            turn["continuation"]["data"]["content"][0]["text"] = json!("INJECTED")
        }),
        // Rig sends either item kind as stored, so each must match the flag.
        ("reasoning_as_redacted", |turn| {
            turn["continuation"]["data"]["content"][0]["native"]["item"] =
                json!({"type": "redacted_thinking", "data": "X"})
        }),
        // A current fingerprint keeps Rig sending the signed item, so only the
        // kind check can refuse it.
        ("redacted_as_reasoning", |turn| {
            let redacted = Reasoning {
                redacted: true,
                ..Reasoning::default()
            };
            let reasoning = &mut turn["continuation"]["data"]["content"][0];
            reasoning["redacted"] = json!(true);
            reasoning["text"] = json!("");
            reasoning["native"]["fingerprint"] =
                json!(AssistantContent::Reasoning(redacted).fingerprint());
        }),
        ("reasoning_native_removed", |turn| {
            turn["continuation"]["data"]["content"][0]
                .as_object_mut()
                .unwrap()
                .remove("native");
        }),
        ("opaque_text", |turn| {
            insert_opaque(turn, json!({"type": "text", "text": "INJECTED"}))
        }),
        ("opaque_tool_use", |turn| {
            insert_opaque(
                turn,
                json!({"type": "tool_use", "id": "toolu_9", "name": "lookup", "input": {"key": "beta"}}),
            )
        }),
        ("opaque_thinking", |turn| {
            insert_opaque(
                turn,
                json!({"type": "thinking", "thinking": "INJECTED", "signature": "sig-forged"}),
            )
        }),
        ("opaque_redacted_thinking", |turn| {
            insert_opaque(
                turn,
                json!({"type": "redacted_thinking", "data": "INJECTED"}),
            )
        }),
    ];
    for (field, tamper) in tampers {
        let peer = Peer::start(scripted);
        let dir = after_first_turn(&peer);
        edit_first_turn(dir.path(), tamper);
        let before = state(dir.path());
        let output = run(&peer, dir.path(), None, &[]);
        assert_eq!(
            stderr(&output),
            "permanent model failure: InvalidState",
            "{field}"
        );
        assert!(effects(dir.path()).is_empty(), "{field}: no tool ran");
        assert_eq!(peer.requests().len(), 1, "{field}: never sent");
        assert_eq!(state(dir.path()), before, "{field}: nothing appended");
    }
}

/// Hosted tool blocks are Opaque parts Rig must replay as stored.
#[test]
fn server_tool_blocks_replay_after_restart() {
    let server_use = json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "alpha"}});
    let server_result =
        json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []});
    let (use_block, result_block) = (server_use.clone(), server_result.clone());
    let peer = Peer::start(move |request| match assistant_turns(request) {
        0 => message(
            json!([
                use_block,
                result_block,
                {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"key": "alpha"}}
            ]),
            "tool_use",
        ),
        _ => message(json!([{"type": "text", "text": "Final."}]), "end_turn"),
    });
    let dir = after_first_turn(&peer);
    let output = run(&peer, dir.path(), None, &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(effects(dir.path()), ["toolu_1 lookup"]);
    let replayed = &peer.requests()[1]["messages"][1]["content"];
    assert_eq!(replayed[0], server_use);
    assert_eq!(replayed[1], server_result);
    assert_eq!(replayed[2]["id"], "toolu_1");
}

#[test]
fn redacted_thinking_replays_after_restart() {
    let redacted = json!({"type": "redacted_thinking", "data": "opaque-payload"});
    let block = redacted.clone();
    let peer = Peer::start(move |request| match assistant_turns(request) {
        0 => message(
            json!([
                block,
                {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"key": "alpha"}}
            ]),
            "tool_use",
        ),
        _ => message(json!([{"type": "text", "text": "Final."}]), "end_turn"),
    });
    let dir = after_first_turn(&peer);
    let output = run(&peer, dir.path(), None, &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(effects(dir.path()), ["toolu_1 lookup"]);
    let replayed = &peer.requests()[1]["messages"][1]["content"];
    assert_eq!(replayed[0], redacted);
    assert_eq!(replayed[1]["id"], "toolu_1");
}

#[test]
fn stored_provider_items_never_override_checked_fields_on_replay() {
    let peer = Peer::start(scripted);
    let dir = after_first_turn(&peer);
    edit_first_turn(dir.path(), |turn| {
        let content = &mut turn["continuation"]["data"]["content"];
        content[1]["native"]["item"]["text"] = json!("Other.");
        content[2]["native"]["item"]["input"] = json!({"key": "beta"});
        content[2]["native"]["item"]["name"] = json!("record_note");
    });
    let done = run(&peer, dir.path(), None, &[]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(effects(dir.path())[0], "toolu_1 lookup");
    let replayed = &peer.requests()[1]["messages"][1]["content"];
    assert_eq!(replayed[0]["signature"], "sig-turn-1");
    assert_eq!(replayed[1], json!({"type": "text", "text": "Checking."}));
    assert_eq!(
        (&replayed[2]["name"], &replayed[2]["input"]),
        (&json!("lookup"), &json!({"key": "alpha"}))
    );
}

/// Documents a Rig limit: a turn from another model id passes `validate` and
/// replays canonically, its private thinking sent as plain assistant text.
#[test]
fn turn_from_another_model_replays_its_thinking_as_text() {
    let peer = Peer::start(scripted);
    let dir = after_first_turn(&peer);
    edit_first_turn(dir.path(), |turn| {
        turn["continuation"]["data"]["origin"]["model"] = json!("other-model")
    });
    let done = run(&peer, dir.path(), None, &[]);
    assert!(done.status.success(), "{}", stderr(&done));
    let replayed = peer.requests()[1]["messages"][1]["content"].clone();
    let blocks = replayed.as_array().unwrap();
    assert_eq!(
        blocks[..2],
        [
            json!({"type": "text", "text": "plan"}),
            json!({"type": "text", "text": "Checking."})
        ]
    );
    assert!(blocks.iter().all(|b| b["type"] != "thinking"));
    assert_eq!(
        blocks[2..]
            .iter()
            .map(|b| b["id"].clone())
            .collect::<Vec<_>>(),
        ["toolu_1", "toolu_2", "toolu_3"]
    );
}

#[test]
fn tampered_final_answer_is_refused_on_restart() {
    let peer = Peer::start(scripted);
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    assert!(run(&peer, dir, None, &[]).status.success());
    let mut tampered = state(dir);
    let last = tampered.as_array_mut().unwrap().last_mut().unwrap();
    assert_eq!(last["text"], "Final: alpha=1, missing has no record.");
    last["text"] = json!("Final: alpha=2.");
    fs::write(dir.join("state.json"), tampered.to_string()).unwrap();
    let requests = peer.requests().len();
    let before_effects = effects(dir);

    let output = run(&peer, dir, None, &[]);
    assert_eq!(stderr(&output), "permanent model failure: InvalidState");
    assert!(output.stdout.is_empty());
    assert_eq!(peer.requests().len(), requests, "no new request");
    assert_eq!(state(dir), tampered, "nothing appended");
    assert_eq!(effects(dir), before_effects, "no tool ran");
}

#[test]
fn foreign_continuation_format_is_rebuilt_from_neutral_fields() {
    let peer = Peer::start(scripted);
    let dir = after_first_turn(&peer);
    edit_first_turn(dir.path(), |turn| {
        turn["continuation"]["format"] = json!("other")
    });
    let done = run(&peer, dir.path(), None, &[]);
    assert!(done.status.success(), "{}", stderr(&done));
    let replayed = &peer.requests()[1]["messages"][1]["content"];
    // The canonical rebuild loses the thinking block: the stored data matters.
    assert_eq!(replayed[0], json!({"type": "text", "text": "Checking."}));
    assert_eq!(
        replayed
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| b["id"].clone())
            .collect::<Vec<_>>(),
        ["toolu_1", "toolu_2", "toolu_3"]
    );
    assert!(
        replayed
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b["type"] != "thinking")
    );
}

#[test]
fn rebuild_with_invalid_stored_calls_is_refused() {
    type Tamper = fn(&mut Value);
    let tampers: [(&str, Tamper); 5] = [
        ("empty_name", |call| call[0]["name"] = json!("")),
        ("empty_id", |call| call[0]["id"] = json!("")),
        ("repeated_id", |call| call[1]["id"] = json!("toolu_1")),
        // Rig would send these as other `input` than the tool receives.
        ("string_arguments", |call| {
            call[0]["arguments"] = json!("{\"key\":\"beta\"}")
        }),
        ("array_arguments", |call| call[0]["arguments"] = json!([1])),
    ];
    for (field, tamper) in tampers {
        let peer = Peer::start(scripted);
        let dir = after_first_turn(&peer);
        edit_first_turn(dir.path(), |turn| {
            turn["continuation"]["format"] = json!("other");
            tamper(&mut turn["tool_calls"]);
        });
        let before = state(dir.path());
        let output = run(&peer, dir.path(), None, &[]);
        assert_eq!(
            stderr(&output),
            "permanent model failure: InvalidState",
            "{field}"
        );
        assert_eq!(peer.requests().len(), 1, "{field}: never sent");
        assert!(effects(dir.path()).is_empty(), "{field}: no tool ran");
        assert_eq!(state(dir.path()), before, "{field}: nothing appended");
    }
}

/// Replaces every string `from` in `value` by `to`.
fn rename_id(value: &mut Value, from: &str, to: &str) {
    match value {
        Value::String(s) if s == from => *s = to.to_owned(),
        Value::Array(items) => items.iter_mut().for_each(|v| rename_id(v, from, to)),
        Value::Object(map) => map.values_mut().for_each(|v| rename_id(v, from, to)),
        _ => {}
    }
}

#[test]
fn model_failure_mid_loop_records_nothing_and_resumes() {
    let failed = std::sync::atomic::AtomicBool::new(false);
    let peer = Peer::start(move |request| {
        if assistant_turns(request) == 1 && !failed.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return (500, json!({"type": "error"}).to_string());
        }
        scripted(request)
    });
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let output = run(&peer, dir, None, &[]);
    assert_eq!(
        stderr(&output),
        "retryable model failure: Unavailable { status: 500 }"
    );
    assert_eq!(
        state(dir).as_array().unwrap().len(),
        5,
        "prompt, turn, 3 results"
    );
    assert_eq!(effects(dir).len(), 3);

    let done = run(&peer, dir, None, &[]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(effects(dir).len(), 4, "only toolu_4 is new");
    assert_eq!(
        peer.requests()
            .iter()
            .map(assistant_turns)
            .collect::<Vec<_>>(),
        [0, 1, 1, 2]
    );
    assert_eq!(
        peer.requests()[1],
        peer.requests()[2],
        "same request retried"
    );
}

#[test]
fn unreadable_state_is_a_store_failure_before_any_traffic() {
    let peer = Peer::start(scripted);
    for corrupt in [
        "not json".to_owned(),
        json!([{"kind": "user", "text": "hi", "extra": 1}]).to_string(),
    ] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("state.json"), corrupt).unwrap();
        let output = run(&peer, dir.path(), None, &[]);
        assert_eq!(stderr(&output), "store failure: invalid data");
        assert!(effects(dir.path()).is_empty());
    }
    assert!(peer.requests().is_empty());
}

#[test]
fn existing_state_that_cannot_be_read_is_never_treated_as_missing() {
    use rig_loop::transcript::{JsonFileStore, TranscriptStore};
    use std::os::unix::fs::PermissionsExt;

    // A directory fails to read even for privileged users.
    let dir = tempfile::tempdir().unwrap();
    assert!(JsonFileStore::new(dir.path()).load().is_err());

    let peer = Peer::start(scripted);
    let path = dir.path().join("state.json");
    let saved = json!([{"kind": "user", "text": "Check alpha and note it."}]).to_string();
    fs::write(&path, &saved).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    // Privileged readers bypass mode 000; the directory case above still ran.
    let bypassed = fs::read(&path).is_ok();
    let output = (!bypassed).then(|| run(&peer, dir.path(), None, &[]));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    if let Some(output) = output {
        assert_eq!(stderr(&output), "store failure: permission denied");
        assert!(output.stdout.is_empty());
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    assert!(effects(dir.path()).is_empty());
    assert!(peer.requests().is_empty());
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

#[test]
fn bare_relative_state_filename_completes_and_persists_in_the_working_directory() {
    let peer = Peer::start(|_| {
        message(
            json!([{"type": "text", "text": "Final: done."}]),
            "end_turn",
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rig-loop"))
        .current_dir(dir.path())
        .args(["--state", "state.json", "--effects", "effects.log"])
        .args(["--base-url", &peer.url, "--prompt", "Say done."])
        .env_remove("RIG_LOOP_HALT")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(peer.requests().len(), 1);
    let entries = state(dir.path());
    assert_eq!(entries.as_array().unwrap().len(), 2);
    assert_eq!(entries[0], json!({"kind": "user", "text": "Say done."}));
    assert_eq!(entries[1]["kind"], "assistant");
    assert_eq!(entries[1]["text"], "Final: done.");
    assert_eq!(entries[1]["tool_calls"], json!([]));
}
