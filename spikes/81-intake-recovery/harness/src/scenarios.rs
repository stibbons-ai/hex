//! Scenarios every candidate runs unchanged. Observed property violations panic with
//! `engine:`; waits that time out are inconclusive (see the crate docs).

use std::time::Duration;

use application::{Acceptance, DocumentReceived, Intake, MessageId, Progress, RunState};
use peer::{Peer, Reply};

use crate::{Engine, HarnessError, Result, WorkerSpec, eventually, evidence};

pub fn intake(name: &str) -> Intake {
    Intake::new(
        MessageId::parse(&format!("<{name}@spike-81.example.test>")).unwrap(),
        5,
    )
    .unwrap()
}

pub fn events(intake: &Intake) -> Vec<DocumentReceived> {
    intake.document_received().collect()
}

pub fn spec(peer: &Peer) -> WorkerSpec {
    WorkerSpec {
        peer: peer.addr(),
        deadline: Duration::from_secs(30),
        attempts: 3,
        variant: "v1",
        halt_after: None,
        halt_after_effect: false,
    }
}

const SETTLE: Duration = Duration::from_secs(60);

pub fn snapshot(engine: &impl Engine, intake: &Intake, label: &str) -> Result<Progress> {
    let progress = engine.progress(intake)?;
    evidence(
        engine,
        format_args!("{label}: {}", serde_json::to_string(&progress).unwrap()),
    );
    Ok(progress)
}

/// Polls progress until `done` holds. A timeout cannot tell a lost or stalled handoff from a
/// slow harness, so it stays a [`HarnessError::Timeout`] and carries the last snapshot.
pub fn progress_until(
    engine: &impl Engine,
    intake: &Intake,
    what: &str,
    timeout: Duration,
    done: impl Fn(&Progress) -> bool,
) -> Result<Progress> {
    let mut last = None;
    eventually(what, timeout, || {
        let p = engine.progress(intake)?;
        if done(&p) {
            return Ok(Some(p));
        }
        last = Some(p);
        Ok(None)
    })
    .map_err(|e| match e {
        HarnessError::Timeout(m) => HarnessError::Timeout(format!(
            "{m}; last snapshot: {}",
            serde_json::to_string(&last).unwrap()
        )),
        e => e,
    })
}

/// Waits until the Intake and every handoff reached a terminal state.
pub fn settled(engine: &impl Engine, intake: &Intake) -> Result<Progress> {
    let progress = progress_until(
        engine,
        intake,
        "intake and five handoffs terminal",
        SETTLE,
        |p| p.handoffs.len() == 5 && terminal(p),
    )?;
    evidence(
        engine,
        format_args!("settled: {}", serde_json::to_string(&progress).unwrap()),
    );
    Ok(progress)
}

/// The Intake and every handoff the engine holds reached a final state.
fn terminal(p: &Progress) -> bool {
    let done = |s: RunState| matches!(s, RunState::Succeeded | RunState::Failed);
    done(p.intake) && p.handoffs.iter().all(|h| done(h.state))
}

pub fn assert_all_succeeded(progress: &Progress) {
    assert_eq!(
        progress.intake,
        RunState::Succeeded,
        "engine: Intake did not succeed: {progress:?}"
    );
    assert!(
        progress.handoffs.len() == 5
            && progress
                .handoffs
                .iter()
                .all(|h| h.state == RunState::Succeeded),
        "engine: not all five consumers succeeded: {progress:?}"
    );
}

/// Each logical consumer finished exactly once at the peer, counted without deduplication.
pub fn assert_each_completed_once(engine: &impl Engine, peer: &Peer, intakes: &[&Intake]) {
    for event in intakes.iter().flat_map(|i| events(i)) {
        assert_eq!(
            peer.completions(event.id),
            1,
            "engine: consumer {} completions",
            event.id
        );
    }
    let total = peer.deliveries().iter().filter(|d| d.completed).count();
    evidence(
        engine,
        format_args!(
            "peer: {total} completed of {} attempts",
            peer.deliveries().len()
        ),
    );
    assert_eq!(
        total,
        5 * intakes.len(),
        "engine: total completions across all consumers"
    );
}

/// Starts v1 with the halt, accepts, waits for the third handoff, SIGKILLs everything and
/// checks the durable boundary from a restarted engine without any worker. The peer holds
/// every consumer, except that with `first_succeeds` consumer 0 is answered and recorded as
/// succeeded before the kill.
pub fn crash_after_three(
    engine: &mut impl Engine,
    peer: &Peer,
    intake: &Intake,
    first_succeeds: bool,
) -> Result<()> {
    peer.set_default(Reply::Hold);
    if first_succeeds {
        peer.script(events(intake)[0].id, &[Reply::Ok]);
    }
    engine.start(WorkerSpec {
        halt_after: Some(3),
        ..spec(peer)
    })?;
    assert_eq!(
        engine.accept(intake)?,
        Acceptance::Accepted,
        "engine: first acceptance"
    );
    engine
        .worker()
        .wait_line("HALT 3", Duration::from_secs(60))?;
    // Let the three accepted consumers reach the peer, so the kill lands mid-effect.
    eventually("three consumer attempts", SETTLE, || {
        Ok((peer.deliveries().len() >= 3).then_some(()))
    })?;
    if first_succeeds {
        progress_until(
            engine,
            intake,
            "handoff 0 succeeded before the kill",
            SETTLE,
            |p| {
                p.handoffs
                    .iter()
                    .any(|h| h.position == 0 && h.state == RunState::Succeeded)
            },
        )?;
    }
    engine.kill();
    engine.restart_infrastructure()?;
    let progress = snapshot(engine, intake, "after kill at 3/5")?;
    assert_eq!(
        progress.intake,
        RunState::Unfinished,
        "engine: Intake must survive the kill unfinished"
    );
    let positions: Vec<u16> = progress.handoffs.iter().map(|h| h.position).collect();
    assert_eq!(
        positions,
        [0, 1, 2],
        "engine: exactly the first three handoffs are durable"
    );
    let expected = |position: u16| match position {
        0 if first_succeeds => RunState::Succeeded,
        _ => RunState::Unfinished,
    };
    assert!(
        progress
            .handoffs
            .iter()
            .all(|h| h.state == expected(h.position)),
        "engine: only an answered consumer can have finished: {progress:?}"
    );
    let completed = peer.deliveries().iter().filter(|d| d.completed).count();
    assert_eq!(
        completed,
        usize::from(first_succeeds),
        "engine: peer completions before the crash"
    );
    evidence(
        engine,
        format_args!("peer attempts before crash: {}", peer.deliveries().len()),
    );
    Ok(())
}

/// Acceptance 1: kill at 3/5 with consumer 0 already succeeded, restart, 5/5 once each and
/// consumer 0 not attempted again; a further restart replays nothing.
pub fn recovers_partial_fan_out(engine: &mut impl Engine) -> Result<()> {
    let peer = Peer::start(Reply::Hold)?;
    let intake = intake("recovers-partial-fan-out");
    crash_after_three(engine, &peer, &intake, true)?;

    peer.set_default(Reply::Ok);
    engine.start(spec(&peer))?;
    let progress = settled(engine, &intake)?;
    assert_all_succeeded(&progress);
    assert_each_completed_once(engine, &peer, &[&intake]);
    assert_eq!(
        peer.attempts(events(&intake)[0].id),
        1,
        "engine: consumer 0, recorded before the kill, was attempted again"
    );
    evidence(
        engine,
        format_args!("diagnose: {}", engine.diagnose(&intake)?),
    );

    // Replay against persistent history: nothing recorded runs again.
    let attempts = peer.deliveries().len();
    engine.kill();
    engine.start(spec(&peer))?;
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(
        peer.deliveries().len(),
        attempts,
        "engine: a restart after completion re-ran recorded work"
    );
    assert_all_succeeded(&snapshot(engine, &intake, "after second restart")?);
    Ok(())
}

/// An Intake accepted while no worker runs executes once when a worker starts: one set of
/// raw parent `HANDOFF` lines and one peer attempt per consumer. The peer holds every
/// consumer, so a second execution cannot hide behind a finished child. Returns the Intake
/// for engine-specific checks of the started worker.
pub fn accepted_while_down_runs_once(engine: &mut impl Engine) -> Result<Intake> {
    let peer = Peer::start(Reply::Hold)?;
    let intake = intake("accepted-while-down");
    // Restate accepts work only for a registered deployment: register, then stop the worker.
    engine.start(spec(&peer))?;
    engine.stop_worker()?;
    assert_eq!(engine.accept(&intake)?, Acceptance::Accepted);
    let queued = snapshot(engine, &intake, "accepted with no worker")?;
    assert_eq!(
        (queued.intake, queued.handoffs.len()),
        (RunState::Unfinished, 0),
        "engine: nothing may run without a worker"
    );

    engine.start(spec(&peer))?;
    progress_until(
        engine,
        &intake,
        "Intake succeeded with five handoffs",
        SETTLE,
        |p| p.intake == RunState::Succeeded && p.handoffs.len() == 5,
    )?;
    eventually("five consumer attempts", SETTLE, || {
        Ok((peer.deliveries().len() >= 5).then_some(()))
    })?;
    // A second execution would announce again and, for a consumer, deliver again; the held
    // attempts stay open for the consumer deadline (30 s), longer than this window.
    std::thread::sleep(Duration::from_secs(3));
    let announcements = announced(engine.worker(), &intake);
    evidence(
        engine,
        format_args!("worker announced positions {announcements:?}"),
    );
    assert_eq!(
        announcements,
        [0, 1, 2, 3, 4],
        "engine: the Intake ran more than once"
    );
    for event in events(&intake) {
        assert_eq!(
            peer.attempts(event.id),
            1,
            "engine: consumer {} attempts",
            event.id
        );
    }
    assert_eq!(peer.deliveries().len(), 5, "engine: total peer attempts");
    evidence(
        engine,
        format_args!("diagnose: {}", engine.diagnose(&intake)?),
    );
    Ok(intake)
}

/// Duplicate submissions, concurrent and after completion and restart, start one run.
pub fn duplicate_submission_starts_once(engine: &mut impl Engine) -> Result<()> {
    let peer = Peer::start(Reply::Ok)?;
    let intake = intake("duplicate-submission");
    engine.start(spec(&peer))?;
    let mut outcomes = engine.accept_concurrently(&intake, 4)?;
    evidence(engine, format_args!("concurrent acceptances: {outcomes:?}"));
    outcomes.sort_by_key(|a| *a == Acceptance::AlreadyAccepted);
    assert_eq!(
        outcomes,
        [
            Acceptance::Accepted,
            Acceptance::AlreadyAccepted,
            Acceptance::AlreadyAccepted,
            Acceptance::AlreadyAccepted
        ],
        "engine: concurrent duplicates"
    );
    assert_all_succeeded(&settled(engine, &intake)?);

    assert_eq!(
        engine.accept(&intake)?,
        Acceptance::AlreadyAccepted,
        "engine: duplicate after completion"
    );
    engine.kill();
    engine.start(spec(&peer))?;
    assert_eq!(
        engine.accept(&intake)?,
        Acceptance::AlreadyAccepted,
        "engine: duplicate after restart"
    );
    std::thread::sleep(Duration::from_secs(5));
    assert_each_completed_once(engine, &peer, &[&intake]);
    Ok(())
}

/// A held consumer times out on its real deadline and fails after its bounded attempts; a
/// flaky one succeeds on its third attempt; a refused one fails at once; the parent and the
/// remaining siblings finish meanwhile.
pub fn bounded_retry_timeout_and_sibling_progress(engine: &mut impl Engine) -> Result<()> {
    let peer = Peer::start(Reply::Ok)?;
    let intake = intake("bounded-retry-timeout");
    let e = events(&intake);
    peer.script(e[0].id, &[Reply::Hold; 10]);
    peer.script(e[1].id, &[Reply::Retry, Reply::Retry]);
    peer.script(e[2].id, &[Reply::Reject]);
    let attempts = 3;
    engine.start(WorkerSpec {
        deadline: Duration::from_millis(700),
        attempts,
        ..spec(&peer)
    })?;
    assert_eq!(engine.accept(&intake)?, Acceptance::Accepted);

    // Siblings 3 and 4 and the parent finish while consumer 0 is still stuck on the peer.
    let early = progress_until(
        engine,
        &intake,
        "parent and siblings 3 and 4 succeeded",
        SETTLE,
        |p| {
            let ok = |pos: u16| {
                p.handoffs
                    .iter()
                    .any(|h| h.position == pos && h.state == RunState::Succeeded)
            };
            p.intake == RunState::Succeeded && ok(3) && ok(4)
        },
    )?;
    evidence(
        engine,
        format_args!("siblings done: {}", serde_json::to_string(&early).unwrap()),
    );
    let held = early
        .handoffs
        .iter()
        .find(|h| h.position == 0)
        .map(|h| h.state);
    assert_eq!(
        held,
        Some(RunState::Unfinished),
        "engine: held consumer 0 must still be running"
    );

    let progress = settled(engine, &intake)?;
    let state = |pos: u16| {
        progress
            .handoffs
            .iter()
            .find(|h| h.position == pos)
            .unwrap()
            .state
    };
    assert_eq!(
        progress.intake,
        RunState::Succeeded,
        "engine: parent waits only for durable handoffs"
    );
    assert_eq!(
        state(0),
        RunState::Failed,
        "engine: timed-out consumer fails after its bound"
    );
    assert_eq!(
        state(1),
        RunState::Succeeded,
        "engine: transient consumer recovers"
    );
    assert_eq!(state(2), RunState::Failed, "engine: refused consumer fails");
    for (pos, expected) in [(0, attempts as usize), (1, 3), (2, 1), (3, 1), (4, 1)] {
        let seen = peer.attempts(e[pos].id);
        evidence(engine, format_args!("consumer {pos}: {seen} attempts"));
        assert_eq!(seen, expected, "engine: attempts of consumer {pos}");
    }
    evidence(
        engine,
        format_args!("diagnose: {}", engine.diagnose(&intake)?),
    );
    Ok(())
}

/// What one engine did when unfinished v1 history met changed (v2) workflow code.
#[derive(Debug)]
pub struct ChangeObservation {
    pub progress: Progress,
    /// Peer completions per handoff, in attachment order.
    pub completions: Vec<usize>,
    /// `HANDOFF` lines the v2 worker printed: the handoffs its replay accepted, in order.
    pub v2_handoffs: Vec<String>,
}

/// After [`crash_after_three`], restarts with v2 (handoffs in reverse order, no versioning)
/// and watches for `window` (or until settled). Asserts nothing: callers pin each engine's
/// behaviour.
pub fn unversioned_change(
    engine: &mut impl Engine,
    peer: &Peer,
    intake: &Intake,
    window: Duration,
) -> Result<ChangeObservation> {
    peer.set_default(Reply::Ok);
    engine.start(WorkerSpec {
        variant: "v2",
        ..spec(peer)
    })?;
    let progress = match settled_within(engine, intake, window)? {
        Some(p) => p,
        None => snapshot(engine, intake, "v2 not settled")?,
    };
    evidence(
        engine,
        format_args!("v2 diagnose: {}", engine.diagnose(intake)?),
    );
    let v2_handoffs: Vec<String> = engine
        .worker()
        .lines()
        .iter()
        .filter(|l| l.starts_with("HANDOFF"))
        .cloned()
        .collect();
    evidence(engine, format_args!("v2 worker handoffs: {v2_handoffs:?}"));
    let completions = events(intake)
        .iter()
        .map(|e| peer.completions(e.id))
        .collect();
    let observation = ChangeObservation {
        progress,
        completions,
        v2_handoffs,
    };
    evidence(engine, format_args!("observation: {observation:?}"));
    Ok(observation)
}

fn settled_within(
    engine: &impl Engine,
    intake: &Intake,
    window: Duration,
) -> Result<Option<Progress>> {
    match progress_until(engine, intake, "settle", window, terminal) {
        Ok(p) => Ok(Some(p)),
        Err(HarnessError::Timeout(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Positions a worker announced as accepted handoffs of `intake`, in announcement order.
pub fn announced(worker: &mut crate::Process, intake: &Intake) -> Vec<u16> {
    let ours: Vec<String> = events(intake).iter().map(|e| e.id.to_string()).collect();
    worker
        .lines()
        .iter()
        .filter_map(|line| {
            let (position, event) = line.strip_prefix("HANDOFF ")?.split_once(' ')?;
            ours.iter()
                .any(|id| id == event)
                .then(|| position.parse().ok())?
        })
        .collect()
}

/// The at-least-once gap both engines document: a consumer whose external effect happened
/// but is not yet recorded repeats the effect after a crash. Exactly-once needs an
/// idempotent peer, not the engine.
pub fn effect_before_record_repeats(engine: &mut impl Engine) -> Result<()> {
    let peer = Peer::start(Reply::Ok)?;
    let intake = intake("effect-before-record");
    engine.start(WorkerSpec {
        halt_after_effect: true,
        ..spec(&peer)
    })?;
    assert_eq!(engine.accept(&intake)?, Acceptance::Accepted);
    eventually("five effects before any record", SETTLE, || {
        let effects = engine
            .worker()
            .lines()
            .iter()
            .filter(|l| l.starts_with("EFFECT"))
            .count();
        Ok((effects == 5).then_some(()))
    })?;
    engine.kill();
    engine.restart_infrastructure()?;
    let progress = snapshot(engine, &intake, "after kill between effect and record")?;
    assert!(
        progress
            .handoffs
            .iter()
            .all(|h| h.state == RunState::Unfinished),
        "engine: no consumer may be recorded before the kill: {progress:?}"
    );

    engine.start(spec(&peer))?;
    assert_all_succeeded(&settled(engine, &intake)?);
    for event in events(&intake) {
        assert_eq!(
            peer.completions(event.id),
            2,
            "engine: effect of {} repeated once",
            event.id
        );
    }
    Ok(())
}
