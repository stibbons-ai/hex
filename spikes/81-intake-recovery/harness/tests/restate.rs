//! A self-hosted restate-server 1.8.2 with the Restate 0.14 Rust SDK, driven through the
//! shared process contract.

use std::time::Duration;

use application::{Acceptance, RunState};
use harness::scenarios::{self, announced, spec};
use harness::{Engine, Restate, Result, WorkerSpec};
use peer::{Peer, Reply};

#[test]
fn recovers_partial_fan_out() -> Result<()> {
    scenarios::recovers_partial_fan_out(&mut Restate::new("recovers-partial-fan-out")?)
}

/// The server keeps the invocation accepted while the endpoint is down and runs it once when
/// the worker returns.
#[test]
fn accepted_while_down_runs_once() -> Result<()> {
    scenarios::accepted_while_down_runs_once(&mut Restate::new("accepted-while-down")?)?;
    Ok(())
}

#[test]
fn duplicate_submission_starts_once() -> Result<()> {
    scenarios::duplicate_submission_starts_once(&mut Restate::new("duplicate-submission")?)
}

#[test]
fn bounded_retry_timeout_and_sibling_progress() -> Result<()> {
    scenarios::bounded_retry_timeout_and_sibling_progress(&mut Restate::new(
        "bounded-retry-timeout",
    )?)
}

#[test]
fn effect_before_record_repeats() -> Result<()> {
    scenarios::effect_before_record_repeats(&mut Restate::new("effect-before-record")?)
}

/// Changed code deployed in place over unfinished history: the server detects the journal
/// mismatch and keeps retrying the Intake instead of running it; handoffs 3 and 4 stay
/// unstarted. Putting the old code back lets the same invocation finish.
#[test]
fn unversioned_change_is_rejected_until_old_code_returns() -> Result<()> {
    let mut engine = Restate::new("unversioned-change")?;
    let intake = scenarios::intake("unversioned-change");
    let peer = Peer::start(Reply::Hold)?;
    scenarios::crash_after_three(&mut engine, &peer, &intake, false)?;
    let observed =
        scenarios::unversioned_change(&mut engine, &peer, &intake, Duration::from_secs(15))?;
    assert_eq!(
        observed.progress.intake,
        RunState::Unfinished,
        "engine: v2 must not finish v1 history"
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
        "engine: no handoff accepted under mismatched code"
    );
    assert_eq!(observed.completions, [1, 1, 1, 0, 0]);
    assert!(
        observed.v2_handoffs.is_empty(),
        "engine: v2 replay got past the mismatch"
    );
    assert!(
        engine.server_logged("[570 Journal mismatch]"),
        "engine: no journal mismatch logged"
    );

    engine.kill();
    engine.start(spec(&peer))?;
    scenarios::assert_all_succeeded(&scenarios::settled(&engine, &intake)?);
    scenarios::assert_each_completed_once(&engine, &peer, &[&intake]);
    Ok(())
}

/// Safe handling: register v2 as a new deployment and keep the v1 endpoint. Old history
/// finishes on v1 (its pinned deployment); new Intakes run on v2. v2 is registered while
/// the v1 worker is down, so the server's retries of the old run could only reach v1 by
/// pinning, not by timing.
#[test]
fn new_deployment_finishes_old_history_on_old_code() -> Result<()> {
    let mut engine = Restate::new("new-deployment")?;
    let peer = Peer::start(Reply::Hold)?;
    let old = scenarios::intake("new-deployment-old");
    // Leaves the server up without any worker.
    scenarios::crash_after_three(&mut engine, &peer, &old, false)?;
    peer.set_default(Reply::Ok);
    let mut v2 = engine.start_deployment(
        "worker-v2",
        WorkerSpec {
            variant: "v2",
            ..spec(&peer)
        },
    )?;
    scenarios::snapshot(&engine, &old, "v2 registered, v1 worker down")?;
    // Restarts v1 on its registered endpoint; it is not registered again.
    engine.start(spec(&peer))?;
    scenarios::assert_all_succeeded(&scenarios::settled(&engine, &old)?);
    harness::evidence(
        &engine,
        format_args!("old diagnose: {}", engine.diagnose(&old)?),
    );
    assert_eq!(
        announced(engine.worker(), &old),
        [0, 1, 2, 3, 4],
        "engine: old run must stay on v1"
    );
    assert!(
        announced(&mut v2, &old).is_empty(),
        "engine: old run moved to v2"
    );

    let new = scenarios::intake("new-deployment-new");
    assert_eq!(engine.accept(&new)?, Acceptance::Accepted);
    scenarios::assert_all_succeeded(&scenarios::settled(&engine, &new)?);
    assert_eq!(
        announced(&mut v2, &new),
        [4, 3, 2, 1, 0],
        "engine: new run must use v2"
    );
    std::thread::sleep(Duration::from_secs(2));
    scenarios::assert_each_completed_once(&engine, &peer, &[&old, &new]);
    Ok(())
}

/// Retention limit: once a completed workflow's retention expires, the same key starts a
/// new run. Consumers are workflows under their own keys with their own retention, so the
/// duplicate is sent only once the parent and all five consumer keys are purged; then it
/// repeats every consumer. Default retention is one day.
#[test]
fn duplicate_after_workflow_retention_runs_again() -> Result<()> {
    let mut engine = Restate::new("retention")?
        .with_server_env("RESTATE_DEFAULT_WORKFLOW_COMPLETION_RETENTION", "1s")
        .with_server_env("RESTATE_DEFAULT_JOURNAL_RETENTION", "1s")
        .with_server_env("RESTATE_WORKER__CLEANUP_INTERVAL", "1s");
    let peer = Peer::start(Reply::Ok)?;
    let intake = scenarios::intake("retention");
    engine.start(spec(&peer))?;
    assert_eq!(engine.accept(&intake)?, Acceptance::Accepted);
    scenarios::assert_all_succeeded(&scenarios::settled(&engine, &intake)?);
    scenarios::assert_each_completed_once(&engine, &peer, &[&intake]);

    let purged = scenarios::progress_until(
        &engine,
        &intake,
        "parent and every consumer purged",
        Duration::from_secs(60),
        |p| p.intake == RunState::Absent && p.handoffs.is_empty(),
    )?;
    harness::evidence(
        &engine,
        format_args!("purged: {}", serde_json::to_string(&purged).unwrap()),
    );
    assert_eq!(
        engine.accept(&intake)?,
        Acceptance::Accepted,
        "engine: expired key accepted as new"
    );
    harness::eventually("second run's consumers", Duration::from_secs(60), || {
        Ok(scenarios::events(&intake)
            .iter()
            .all(|e| peer.completions(e.id) == 2)
            .then_some(()))
    })?;
    Ok(())
}
