//! Embedded Durare 0.5 over SQLite, driven through the shared process contract.

use std::time::Duration;

use application::{Acceptance, RunState};
use harness::scenarios::{self, announced, spec};
use harness::{Durare, Engine, Result, WorkerSpec};
use peer::{Peer, Reply};

#[test]
fn recovers_partial_fan_out() -> Result<()> {
    scenarios::recovers_partial_fan_out(&mut Durare::new("recovers-partial-fan-out")?)
}

/// Recovery runs before `launch` starts the dispatchers, so it never requeues the Intake
/// row the new worker's dispatcher claims: nothing recovered, the Intake row never bumped.
#[test]
fn accepted_while_down_runs_once() -> Result<()> {
    let mut engine = Durare::new("accepted-while-down")?;
    let intake = scenarios::accepted_while_down_runs_once(&mut engine)?;
    let ready = engine.worker().wait_line("READY", Duration::ZERO)?;
    assert_eq!(
        ready, "READY recovered=0",
        "engine: recovery took an ENQUEUED row"
    );
    let rows: Vec<serde_json::Value> = serde_json::from_str(&engine.diagnose(&intake)?)
        .map_err(|e| harness::HarnessError::Process(e.to_string()))?;
    let attempts: Vec<(&str, i64)> = rows
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap_or("?"),
                r["recovery_attempts"].as_i64().unwrap_or(-1),
            )
        })
        .collect();
    assert_eq!(rows.len(), 6, "engine: Intake and five consumer rows");
    assert!(
        attempts.iter().all(|&(_, n)| n == 0),
        "engine: recovery_attempts per row: {attempts:?}"
    );
    Ok(())
}

#[test]
fn duplicate_submission_starts_once() -> Result<()> {
    scenarios::duplicate_submission_starts_once(&mut Durare::new("duplicate-submission")?)
}

#[test]
fn bounded_retry_timeout_and_sibling_progress() -> Result<()> {
    scenarios::bounded_retry_timeout_and_sibling_progress(&mut Durare::new(
        "bounded-retry-timeout",
    )?)
}

#[test]
fn effect_before_record_repeats() -> Result<()> {
    scenarios::effect_before_record_repeats(&mut Durare::new("effect-before-record")?)
}

/// Reproducer of an intrinsic Durare 0.5 gap: replay matches a child-workflow start by
/// workflow name and position only, so reordered handoffs re-attach to the wrong children,
/// handoffs 3 and 4 are never started and the Intake still succeeds. `verify_replay`, the
/// documented pre-deploy check, run on the unfinished v1 history before any v2 worker,
/// reports no divergence.
#[test]
fn unversioned_change_silently_drops_handoffs() -> Result<()> {
    let mut engine = Durare::new("unversioned-change")?;
    let intake = scenarios::intake("unversioned-change");
    let peer = Peer::start(Reply::Hold)?;
    scenarios::crash_after_three(&mut engine, &peer, &intake, false)?;
    let verified = engine.verify(
        &intake,
        WorkerSpec {
            variant: "v2",
            ..spec(&peer)
        },
    )?;
    harness::evidence(
        &engine,
        format_args!("verify_replay v2 before deploy: {verified}"),
    );
    assert_eq!(
        verified, "divergence=None matched=3 recorded=3",
        "engine: verify_replay of v2 over the unfinished v1 history"
    );
    let observed =
        scenarios::unversioned_change(&mut engine, &peer, &intake, Duration::from_secs(15))?;

    assert_eq!(
        observed.progress.intake,
        RunState::Succeeded,
        "engine: v2 replay finished the Intake"
    );
    let positions: Vec<u16> = observed
        .progress
        .handoffs
        .iter()
        .map(|h| h.position)
        .collect();
    assert_eq!(
        positions,
        [0, 1, 2],
        "engine: handoffs 3 and 4 were never started"
    );
    assert_eq!(
        observed.completions,
        [1, 1, 1, 0, 0],
        "engine: consumers 3 and 4 never ran"
    );
    assert_eq!(
        observed.v2_handoffs.len(),
        5,
        "engine: v2 believed it handed off all five"
    );
    Ok(())
}

/// Safe handling: the same change behind `ctx.patch` finishes old history on the old path
/// and runs new Intakes on the new one.
#[test]
fn patched_change_finishes_old_history_on_old_path() -> Result<()> {
    let mut engine = Durare::new("patched-change")?;
    let peer = Peer::start(Reply::Hold)?;
    let old = scenarios::intake("patched-change-old");
    scenarios::crash_after_three(&mut engine, &peer, &old, false)?;
    peer.set_default(Reply::Ok);
    engine.start(WorkerSpec {
        variant: "v2-versioned",
        ..spec(&peer)
    })?;
    scenarios::assert_all_succeeded(&scenarios::settled(&engine, &old)?);
    assert_eq!(
        announced(engine.worker(), &old),
        [0, 1, 2, 3, 4],
        "engine: old run must keep v1 order"
    );

    let new = scenarios::intake("patched-change-new");
    assert_eq!(engine.accept(&new)?, Acceptance::Accepted);
    scenarios::assert_all_succeeded(&scenarios::settled(&engine, &new)?);
    assert_eq!(
        announced(engine.worker(), &new),
        [4, 3, 2, 1, 0],
        "engine: new run takes the v2 order"
    );
    std::thread::sleep(Duration::from_secs(2));
    scenarios::assert_each_completed_once(&engine, &peer, &[&old, &new]);
    Ok(())
}

/// Version limit: recovery only resumes runs stamped with the executor's application
/// version. A worker of another version leaves old history untouched until a worker of the
/// old version returns.
#[test]
fn other_app_version_leaves_old_history_unrecovered() -> Result<()> {
    let mut engine = Durare::new("app-version")?;
    let peer = Peer::start(Reply::Hold)?;
    let intake = scenarios::intake("app-version");
    scenarios::crash_after_three(&mut engine, &peer, &intake, false)?;
    peer.set_default(Reply::Ok);
    let attempts_before = peer.deliveries().len();

    engine.set_app_version("spike-81-next");
    engine.start(spec(&peer))?;
    let ready = engine.worker().wait_line("READY", Duration::from_secs(1))?;
    std::thread::sleep(Duration::from_secs(5));
    let progress = scenarios::snapshot(&engine, &intake, "under another app version")?;
    assert_eq!(
        peer.deliveries().len(),
        attempts_before,
        "engine: another version attempted an old consumer"
    );
    assert!(
        progress
            .handoffs
            .iter()
            .all(|h| h.state == RunState::Unfinished),
        "engine: old handoffs must stay unfinished: {progress:?}"
    );
    assert_eq!(
        ready, "READY recovered=0",
        "engine: other version recovered old runs"
    );
    assert_eq!(
        progress.intake,
        RunState::Unfinished,
        "engine: old Intake stays unfinished"
    );
    assert_eq!(
        progress.handoffs.len(),
        3,
        "engine: no new handoff under another version"
    );

    engine.kill();
    engine.set_app_version("spike-81");
    engine.start(spec(&peer))?;
    scenarios::assert_all_succeeded(&scenarios::settled(&engine, &intake)?);
    scenarios::assert_each_completed_once(&engine, &peer, &[&intake]);
    Ok(())
}
