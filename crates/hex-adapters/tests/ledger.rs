//! The operation use cases against the real SQLite ledger in a temporary file.

use std::cell::RefCell;
use std::path::PathBuf;

use hex_adapters::ledger::SqliteLedger;
use hex_application::{
    Clock, DispatchPending, LedgerError, OperationLedger, PendingRun, Perform, PerformFailed,
    RegisterOperation, Registration, StartOperation,
};
use hex_domain::{
    EventId, OccurredAt, OperationAccepted, OperationId, OperationName, OperationRetried,
    OperationState, OperationSucceeded, RunId,
};
use rusqlite::Connection;
use tempfile::TempDir;

const AT: u64 = 1_796_081_400_000;

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> OccurredAt {
        OccurredAt::from_unix_millis(AT)
    }
}

/// Records each performed run; fails the first `failures` calls.
#[derive(Default)]
struct Effects {
    done: RefCell<Vec<PendingRun>>,
    failures: RefCell<usize>,
}

impl Perform for Effects {
    fn perform(&self, run: &PendingRun) -> Result<(), PerformFailed> {
        let mut failures = self.failures.borrow_mut();
        if *failures > 0 {
            *failures -= 1;
            return Err(PerformFailed("peer refused".into()));
        }
        self.done.borrow_mut().push(run.clone());
        Ok(())
    }
}

struct State {
    _dir: TempDir,
    path: PathBuf,
}

impl State {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hex.sqlite");
        Self { _dir: dir, path }
    }

    fn open(&self) -> SqliteLedger {
        SqliteLedger::open(&self.path).unwrap()
    }

    /// Raw access, only while no ledger holds the file.
    fn raw(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }
}

fn name(text: &str) -> OperationName {
    OperationName::parse(text).unwrap()
}

fn start(ledger: &SqliteLedger, text: &str) -> (OperationId, Registration) {
    let started = RegisterOperation::new(ledger, &FixedClock)
        .start(&name(text))
        .unwrap();
    (started.operation, started.registration)
}

fn accepted_run(registration: Registration) -> RunId {
    match registration {
        Registration::Accepted { run } => run,
        other => panic!("not newly accepted: {other:?}"),
    }
}

#[test]
fn identities_are_stored_as_their_16_uuid_bytes() {
    let state = State::new();
    let (operation, registration) = start(&state.open(), "alpha");
    let run = accepted_run(registration);

    let raw = state.raw();
    let (kind, id, run_kind, stored_run): (String, Vec<u8>, String, Vec<u8>) = raw
        .query_row(
            "SELECT typeof(id), id, typeof(run), run FROM operations",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!((kind.as_str(), run_kind.as_str()), ("blob", "blob"));
    assert_eq!(id, operation.to_bytes());
    assert_eq!(stored_run, run.to_bytes());

    let (kind, event_operation, event_run, at): (String, Vec<u8>, Vec<u8>, i64) = raw
        .query_row(
            "SELECT kind, operation, run, occurred_at FROM operation_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(kind, "accepted");
    assert_eq!(event_operation, operation.to_bytes());
    assert_eq!(event_run, run.to_bytes());
    assert_eq!(at, AT as i64);
}

#[test]
fn accepted_work_survives_reopen_and_repeated_starts_never_repeat_success() {
    let state = State::new();
    let (operation, registration) = start(&state.open(), "alpha");
    let run = accepted_run(registration);

    let ledger = state.open();
    let pending = ledger.pending().unwrap();
    assert_eq!(
        pending,
        [PendingRun {
            operation,
            run,
            name: name("alpha")
        }]
    );
    assert_eq!(
        start(&ledger, "alpha").1,
        Registration::Existing {
            run,
            state: OperationState::Pending
        }
    );

    let effects = Effects::default();
    let done = DispatchPending::new(&ledger, &effects, &FixedClock)
        .dispatch()
        .unwrap();
    assert_eq!(done.succeeded, [run]);
    assert_eq!(*effects.done.borrow(), pending);
    assert_eq!(
        start(&ledger, "alpha").1,
        Registration::Existing {
            run,
            state: OperationState::Succeeded
        }
    );
    drop(ledger);

    let ledger = state.open();
    assert_eq!(ledger.pending().unwrap(), []);
    let again = Effects::default();
    let done = DispatchPending::new(&ledger, &again, &FixedClock)
        .dispatch()
        .unwrap();
    assert!(done.succeeded.is_empty() && again.done.borrow().is_empty());
    drop(ledger);

    let kinds: Vec<String> = state
        .raw()
        .prepare("SELECT kind FROM operation_events ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(kinds, ["accepted", "succeeded"]);
}

fn succeeded(operation: OperationId, run: RunId) -> OperationSucceeded {
    OperationSucceeded {
        id: EventId::generate(),
        operation,
        run,
        at: FixedClock.now(),
    }
}

fn retried(id: EventId, operation: OperationId, failed: RunId) -> OperationRetried {
    OperationRetried {
        id,
        operation,
        failed,
        run: RunId::generate(),
        at: FixedClock.now(),
    }
}

/// `(kind, run, failed_run)` of each event of `operation`, oldest first.
fn events(state: &State, operation: OperationId) -> Vec<(String, Vec<u8>, Option<Vec<u8>>)> {
    state
        .raw()
        .prepare(
            "SELECT kind, run, failed_run FROM operation_events WHERE operation = ?1
             ORDER BY rowid",
        )
        .unwrap()
        .query_map([operation.to_bytes()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_failed_run_is_replaced_by_a_fresh_attempt_at_the_same_operation() {
    let state = State::new();
    let ledger = state.open();
    let (operation, registration) = start(&ledger, "alpha");
    let failed = accepted_run(registration);
    let bravo = accepted_run(start(&ledger, "bravo").1);
    let effects = Effects {
        failures: RefCell::new(1),
        ..Effects::default()
    };

    let first = DispatchPending::new(&ledger, &effects, &FixedClock)
        .dispatch()
        .unwrap();
    assert_eq!(
        first.failed.iter().map(|(run, _)| *run).collect::<Vec<_>>(),
        [failed]
    );
    assert_eq!(first.succeeded, [bravo]);
    drop(ledger);

    // Durable: after reopening, alpha is pending under a new run; the failed one is gone.
    let ledger = state.open();
    let [pending] = &ledger.pending().unwrap()[..] else {
        panic!("not exactly alpha pending");
    };
    assert_eq!(
        (pending.operation, &pending.name),
        (operation, &name("alpha"))
    );
    let attempt = pending.run;
    assert_ne!(attempt, failed);
    assert!(matches!(
        ledger.record_success(&succeeded(operation, failed)),
        Err(LedgerError::NotPending)
    ));
    assert!(matches!(
        ledger.retry(&retried(EventId::generate(), operation, failed)),
        Err(LedgerError::NotPending)
    ));
    assert_eq!(
        start(&ledger, "alpha").1,
        Registration::Existing {
            run: attempt,
            state: OperationState::Pending
        }
    );

    let second = DispatchPending::new(&ledger, &effects, &FixedClock)
        .dispatch()
        .unwrap();
    assert!(second.failed.is_empty());
    assert_eq!(second.succeeded, [attempt]);
    let runs: Vec<RunId> = effects.done.borrow().iter().map(|p| p.run).collect();
    assert_eq!(runs, [bravo, attempt]);
    assert_eq!(
        start(&ledger, "alpha").1,
        Registration::Existing {
            run: attempt,
            state: OperationState::Succeeded
        }
    );
    // A succeeded operation is neither dispatched nor retried again.
    assert!(matches!(
        ledger.retry(&retried(EventId::generate(), operation, attempt)),
        Err(LedgerError::NotPending)
    ));
    let third = DispatchPending::new(&ledger, &effects, &FixedClock)
        .dispatch()
        .unwrap();
    assert!(third.succeeded.is_empty() && third.failed.is_empty());
    assert_eq!(effects.done.borrow().len(), 2);
    drop(ledger);

    let (failed, attempt) = (failed.to_bytes().to_vec(), attempt.to_bytes().to_vec());
    assert_eq!(
        events(&state, operation),
        [
            ("accepted".into(), failed.clone(), None),
            ("retried".into(), attempt.clone(), Some(failed)),
            ("succeeded".into(), attempt, None),
        ]
    );
}

#[test]
fn a_retry_that_cannot_record_its_event_changes_nothing() {
    let state = State::new();
    let ledger = state.open();
    let (alpha, registration) = start(&ledger, "alpha");
    let alpha_run = accepted_run(registration);
    let (bravo, registration) = start(&ledger, "bravo");
    let bravo_run = accepted_run(registration);
    let id = EventId::generate();
    ledger.retry(&retried(id, alpha, alpha_run)).unwrap();

    // The event id is taken, so the event insert fails after the run was replaced.
    assert!(matches!(
        ledger.retry(&retried(id, bravo, bravo_run)),
        Err(LedgerError::Storage {
            during: "retry the run",
            ..
        })
    ));
    let bravo_pending = ledger
        .pending()
        .unwrap()
        .into_iter()
        .find(|p| p.operation == bravo);
    assert_eq!(bravo_pending.unwrap().run, bravo_run);
    drop(ledger);
    assert_eq!(events(&state, bravo).len(), 1, "only bravo's acceptance");
}

/// Registers `text` directly with the given accepted event id.
fn register(
    ledger: &SqliteLedger,
    id: EventId,
    text: &str,
) -> Result<(OperationId, RunId), LedgerError> {
    let operation = OperationId::derive(&name(text));
    let run = RunId::generate();
    let accepted = OperationAccepted {
        id,
        operation,
        run,
        at: FixedClock.now(),
    };
    ledger
        .register(&name(text), &accepted)
        .map(|registration| (operation, accepted_run(registration)))
}

#[test]
fn a_registration_that_cannot_record_its_event_changes_nothing() {
    let state = State::new();
    let ledger = state.open();
    let id = EventId::generate();
    let (alpha, alpha_run) = register(&ledger, id, "alpha").unwrap();

    // The event id is taken, so the event insert fails after the operation row was written.
    assert!(matches!(
        register(&ledger, id, "bravo"),
        Err(LedgerError::Storage {
            during: "register the operation",
            ..
        })
    ));
    let pending: Vec<_> = ledger
        .pending()
        .unwrap()
        .into_iter()
        .map(|p| (p.operation, p.run))
        .collect();
    assert_eq!(pending, [(alpha, alpha_run)]);
    drop(ledger);
    let bravo = OperationId::derive(&name("bravo"));
    assert!(events(&state, bravo).is_empty(), "no bravo events");
    assert_eq!(
        events(&state, alpha),
        [("accepted".into(), alpha_run.to_bytes().to_vec(), None)]
    );
}

#[test]
fn a_success_that_cannot_record_its_event_changes_nothing() {
    let state = State::new();
    let ledger = state.open();
    let id = EventId::generate();
    let (alpha, alpha_run) = register(&ledger, id, "alpha").unwrap();

    // The event id is taken, so the event insert fails after the state was updated.
    let taken = OperationSucceeded {
        id,
        ..succeeded(alpha, alpha_run)
    };
    assert!(matches!(
        ledger.record_success(&taken),
        Err(LedgerError::Storage {
            during: "record the success",
            ..
        })
    ));
    let pending: Vec<_> = ledger
        .pending()
        .unwrap()
        .into_iter()
        .map(|p| (p.operation, p.run))
        .collect();
    assert_eq!(pending, [(alpha, alpha_run)]);
    drop(ledger);
    assert_eq!(
        events(&state, alpha),
        [("accepted".into(), alpha_run.to_bytes().to_vec(), None)]
    );
}

#[test]
fn events_are_immutable() {
    let state = State::new();
    start(&state.open(), "alpha");
    let raw = state.raw();
    for statement in [
        "UPDATE operation_events SET occurred_at = 0",
        "DELETE FROM operation_events",
    ] {
        let e = raw.execute(statement, []).unwrap_err();
        assert!(e.to_string().contains("immutable"), "{statement}: {e}");
    }
}

/// Opens a ledger whose only operation row was rewritten by `corrupt`.
fn corrupted(corrupt: &str) -> (State, SqliteLedger) {
    let state = State::new();
    start(&state.open(), "alpha");
    let raw = state.raw();
    raw.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    raw.execute(corrupt, []).unwrap();
    drop(raw);
    let ledger = state.open();
    (state, ledger)
}

#[test]
fn invalid_stored_values_are_rejected_on_read() {
    // A version-4 UUID, a valid UUIDv5 of another name, and a valid run (v7).
    let v4 = "X'01890a5dac96474bbcceb302099a8057'";
    let bravo = OperationId::derive(&name("bravo")).to_bytes();
    let bravo = format!("X'{}'", bravo.map(|b| format!("{b:02x}")).concat());
    for (corrupt, what) in [
        (format!("UPDATE operations SET run = {v4}"), "run id"),
        (format!("UPDATE operations SET id = {v4}"), "operation id"),
        (
            format!("UPDATE operations SET id = {bravo}"),
            "operation id",
        ),
        (
            "UPDATE operations SET name = 'Alpha'".into(),
            "operation name",
        ),
    ] {
        let (_state, ledger) = corrupted(&corrupt);
        match ledger.pending() {
            Err(LedgerError::Corrupt(found)) => assert_eq!(found, what, "{corrupt}"),
            other => panic!("{corrupt}: {other:?}"),
        }
    }

    let (_state, ledger) = corrupted(&format!("UPDATE operations SET run = {v4}"));
    assert!(matches!(
        RegisterOperation::new(&ledger, &FixedClock).start(&name("alpha")),
        Err(LedgerError::Corrupt("run id"))
    ));

    // The schema refuses identities that are not 16-byte BLOBs at all.
    let state = State::new();
    start(&state.open(), "alpha");
    let raw = state.raw();
    for corrupt in [
        "UPDATE operations SET run = X'00'",
        "UPDATE operations SET run = 'run_01890a5d-ac96-774b-bcce-b302099a8057'",
        "UPDATE operations SET state = 'done'",
    ] {
        assert!(raw.execute(corrupt, []).is_err(), "{corrupt}");
    }
    // A failed run is recorded exactly on `retried` events, as 16 bytes.
    let operation = OperationId::derive(&name("alpha")).to_bytes();
    let insert = |kind: &str, failed_run: &str| {
        raw.execute(
            &format!(
                "INSERT INTO operation_events (id, kind, operation, run, failed_run, occurred_at)
                 VALUES (randomblob(16), '{kind}', ?1, randomblob(16), {failed_run}, 0)"
            ),
            [operation],
        )
    };
    insert("retried", "randomblob(16)").unwrap();
    for (kind, failed_run) in [
        ("retried", "NULL"),
        ("accepted", "X'01890a5dac96774bbcceb302099a8057'"),
        ("retried", "X'00'"),
    ] {
        assert!(insert(kind, failed_run).is_err(), "{kind} {failed_run}");
    }
}

#[test]
fn one_process_at_a_time_and_unknown_schemas_are_refused() {
    let state = State::new();
    let held = state.open();
    assert!(matches!(
        SqliteLedger::open(&state.path),
        Err(LedgerError::InUse)
    ));
    drop(held);
    assert!(SqliteLedger::open(&state.path).is_ok());

    state
        .raw()
        .execute_batch("PRAGMA user_version = 2")
        .unwrap();
    assert!(matches!(
        SqliteLedger::open(&state.path),
        Err(LedgerError::Corrupt("schema version"))
    ));
}
