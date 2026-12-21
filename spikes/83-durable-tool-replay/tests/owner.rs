//! The `retry_workflow` tool against the real SQLite effect owner: the guards that keep one
//! operation identity to one retry of one failed Run. Read back from the persisted file.

use std::path::PathBuf;

use durable_tool_replay::application::{
    ConversationId, OperationId, RetryRun, RetryWorkflowTool, RunId,
};
use durable_tool_replay::run_store::{CallRow, SqliteRuns, snapshot};
use rig_loop::agent::{ToolInfraError, ToolRunner};
use rig_loop::transcript::{ToolCall, ToolOutcome};
use serde_json::{Value, json};
use uuid::Uuid;

fn conversation() -> ConversationId {
    ConversationId::from_uuid(Uuid::from_u128(7))
}

fn fresh_store(name: &str) -> (PathBuf, SqliteRuns) {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("owner-{name}.db"));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    (path.clone(), SqliteRuns::new(path, None))
}

fn failed_run(store: &SqliteRuns, work: &str) -> RunId {
    let run = RunId::from_uuid(Uuid::now_v7());
    store.seed_failed(run, work).unwrap();
    run
}

fn run_tool(
    store: &SqliteRuns,
    name: &str,
    arguments: Value,
) -> Result<ToolOutcome, ToolInfraError> {
    RetryWorkflowTool {
        conversation: conversation(),
        control: store,
    }
    .run(&ToolCall {
        id: "call_bad".into(),
        name: name.into(),
        arguments,
    })
}

fn call(store: &SqliteRuns, call_id: &str, run: RunId) -> ToolOutcome {
    RetryWorkflowTool {
        conversation: conversation(),
        control: store,
    }
    .run(&ToolCall {
        id: call_id.into(),
        name: "retry_workflow".into(),
        arguments: json!({ "run_id": run.to_string() }),
    })
    .expect("owner reachable")
}

/// Model output the tool cannot act on fails back to the model without reaching the owner.
#[test]
fn unknown_tools_and_bad_run_ids_reach_no_owner() {
    let (path, store) = fresh_store("bad-calls");
    let failed = failed_run(&store, "w-a");
    let id = failed.to_string();
    let cases = [
        ("delete_workflow", json!({ "run_id": id }), "unknown tool"),
        ("retry_workflow", json!({}), "run_id must be a Run ID"),
        (
            "retry_workflow",
            json!({ "run_id": 7 }),
            "run_id must be a Run ID",
        ),
        (
            "retry_workflow",
            json!({ "run_id": id.to_uppercase() }),
            "run_id must be a Run ID",
        ),
        (
            "retry_workflow",
            json!({ "run_id": failed.uuid().to_string() }),
            "run_id must be a Run ID",
        ),
    ];
    for (name, arguments, error) in cases {
        assert_eq!(
            run_tool(&store, name, arguments.clone()).expect("no infrastructure failure"),
            ToolOutcome::Failed(error.into()),
            "{name} {arguments}"
        );
    }
    let (runs, calls) = snapshot(&path).unwrap();
    assert_eq!(runs.len(), 1, "no Run created: {runs:?}");
    assert!(calls.is_empty(), "no call reached the owner: {calls:?}");
}

/// An owner that cannot open its store is an infrastructure failure, not a model-visible one.
#[test]
fn an_unopenable_store_is_an_infrastructure_failure() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("owner-store-is-a-dir");
    std::fs::create_dir_all(&dir).unwrap();
    let store = SqliteRuns::new(&dir, None);
    let run = RunId::from_uuid(Uuid::now_v7());
    let error = run_tool(
        &store,
        "retry_workflow",
        json!({ "run_id": run.to_string() }),
    )
    .expect_err("unopenable store");
    assert_eq!(error.tool, "retry_workflow");
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "nothing written"
    );
}

/// Only `seed` creates a store: a worker pointed at a missing file reports an infrastructure
/// failure instead of a fresh empty store's "not a failed Run", and creates nothing.
#[test]
fn a_missing_store_is_an_infrastructure_failure_and_stays_missing() {
    let (path, store) = fresh_store("missing");
    let run = RunId::from_uuid(Uuid::now_v7());
    let error = run_tool(
        &store,
        "retry_workflow",
        json!({ "run_id": run.to_string() }),
    )
    .expect_err("missing store");
    assert_eq!(error.tool, "retry_workflow");
    assert_eq!(snapshot(&path).unwrap(), (Vec::new(), Vec::new()));
    for suffix in ["", "-wal", "-shm"] {
        let file = format!("{}{suffix}", path.display());
        assert!(!std::path::Path::new(&file).exists(), "{file} created");
    }
}

#[test]
fn an_operation_reused_for_another_run_is_refused() {
    let (path, store) = fresh_store("reuse");
    let a = failed_run(&store, "w-a");
    let b = failed_run(&store, "w-b");

    let first = call(&store, "call_0", a);
    let conflict = call(&store, "call_0", b);
    let replay = call(&store, "call_0", a);

    let (runs, calls) = snapshot(&path).unwrap();
    assert_eq!(runs.len(), 3, "one retry Run in total: {runs:?}");
    let retry = &runs[2];
    assert_eq!(
        (retry.retry_of, retry.work.as_str(), retry.attempt),
        (Some(a), "w-a", 2)
    );
    let started = serde_json::to_string(&RetryRun {
        failed: a,
        retry: retry.id,
        attempt: 2,
    })
    .unwrap();
    assert_eq!(first, ToolOutcome::Succeeded(started.clone()));
    assert_eq!(
        conflict,
        ToolOutcome::Failed(format!(
            "call call_0 already retried {a}; {b} was not retried"
        ))
    );
    assert_eq!(
        replay,
        ToolOutcome::Succeeded(started),
        "same-target replay"
    );

    let op = OperationId::of_call(conversation(), "call_0");
    assert_eq!(
        calls,
        [
            CallRow {
                operation: op,
                failed: a,
                retry: Some(retry.id)
            },
            CallRow {
                operation: op,
                failed: b,
                retry: None
            },
            CallRow {
                operation: op,
                failed: a,
                retry: Some(retry.id)
            },
        ]
    );
}

#[test]
fn missing_and_unfailed_targets_create_no_run() {
    let (path, store) = fresh_store("not-retryable");
    let failed = failed_run(&store, "w-a");
    let missing = RunId::from_uuid(Uuid::now_v7());

    assert_eq!(
        call(&store, "call_missing", missing),
        ToolOutcome::Failed(format!("{missing} is not a failed Run"))
    );
    assert!(matches!(
        call(&store, "call_retry", failed),
        ToolOutcome::Succeeded(_)
    ));
    let (runs, _) = snapshot(&path).unwrap();
    let pending = runs[1].id;
    assert_eq!(runs[1].status, "pending");
    assert_eq!(
        call(&store, "call_pending", pending),
        ToolOutcome::Failed(format!("{pending} is not a failed Run"))
    );

    let (runs, calls) = snapshot(&path).unwrap();
    assert_eq!(
        runs.len(),
        2,
        "no Run for missing or pending targets: {runs:?}"
    );
    let op = |id| OperationId::of_call(conversation(), id);
    assert_eq!(
        calls,
        [
            CallRow {
                operation: op("call_missing"),
                failed: missing,
                retry: None
            },
            CallRow {
                operation: op("call_retry"),
                failed,
                retry: Some(pending)
            },
            CallRow {
                operation: op("call_pending"),
                failed: pending,
                retry: None
            },
        ]
    );
}
