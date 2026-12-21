//! The operation use cases against the real SQLite ledger in a temporary file.

use std::cell::{Cell, RefCell};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use hex_adapters::ledger::SqliteLedger;
use hex_application::{
    Clock, DispatchAborted, DispatchPending, LedgerError, OperationLedger, PendingRun, Perform,
    PerformFailed, RegisterOperation, Registration, StartFailed, StartOperation, StorageCause,
    Unrecorded,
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
    // A version-4 UUID (as run and as id), a valid UUIDv5 of another name (as id), and a
    // non-canonical name.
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
        Err(StartFailed::Ledger(LedgerError::Corrupt("run id")))
    ));

    // The schema refuses identities that are not 16-byte BLOBs, and unknown states, at all.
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
    start(&SqliteLedger::open(&state.path).unwrap(), "alpha");

    // A newer build's file is refused as unsupported, not as damaged, and left as it was.
    state
        .raw()
        .execute_batch("PRAGMA user_version = 2")
        .unwrap();
    let before = fs::read(&state.path).unwrap();
    let e = SqliteLedger::open(&state.path).err().unwrap();
    assert!(
        matches!(
            e,
            LedgerError::UnsupportedSchema {
                found: 2,
                expected: 1
            }
        ),
        "{e:?}"
    );
    assert_eq!(
        e.to_string(),
        "stored schema version 2 is not supported (this build reads 1)"
    );
    assert_eq!(fs::read(&state.path).unwrap(), before);
    let raw = state.raw();
    let operations: i64 = raw
        .query_row("SELECT count(*) FROM operations", [], |row| row.get(0))
        .unwrap();
    assert_eq!(operations, 1);
}

/// Stands in for raw store text that must never reach an error.
const MARKER: &str = "raw-store-text-5f1c";

#[test]
fn storage_failures_name_a_safe_cause_only() {
    // A schema rule whose refusal quotes the marker.
    let state = State::new();
    drop(state.open());
    state
        .raw()
        .execute_batch(&format!(
            "CREATE TRIGGER refuse BEFORE INSERT ON operations
             BEGIN SELECT RAISE(ABORT, '{MARKER}'); END;"
        ))
        .unwrap();
    let e = register(&state.open(), EventId::generate(), "alpha").unwrap_err();
    assert!(
        matches!(
            e,
            LedgerError::Storage {
                during: "register the operation",
                cause: StorageCause::Constraint
            }
        ),
        "{e:?}"
    );
    assert_eq!(
        e.to_string(),
        "cannot register the operation: refused by a schema rule"
    );
    assert!(!format!("{e:?}").contains(MARKER));

    // A file the service may not write.
    let state = State::new();
    drop(state.open());
    fs::set_permissions(&state.path, fs::Permissions::from_mode(0o400)).unwrap();
    let e = register(&state.open(), EventId::generate(), "alpha").unwrap_err();
    assert!(
        matches!(
            e,
            LedgerError::Storage {
                during: "register the operation",
                cause: StorageCause::ReadOnly
            }
        ),
        "{e:?}"
    );

    // A file that cannot be created.
    let state = State::new();
    let e = SqliteLedger::open(&state.path.join("missing/hex.sqlite"))
        .err()
        .unwrap();
    assert!(
        matches!(
            e,
            LedgerError::Storage {
                during: "open the state file",
                cause: StorageCause::CannotOpen
            }
        ),
        "{e:?}"
    );
}

/// The real ledger, except that the next listing, or the next success or retry of the set
/// operation, is refused once, as a failed read or write, before reaching the store.
struct FailOnce {
    inner: SqliteLedger,
    pending: Cell<bool>,
    success: Cell<Option<OperationId>>,
    retry: Cell<Option<OperationId>>,
}

const WRITE_FAILED: LedgerError = LedgerError::Storage {
    during: "record the outcome",
    cause: StorageCause::Io,
};

impl OperationLedger for FailOnce {
    fn register(
        &self,
        name: &OperationName,
        accepted: &OperationAccepted,
    ) -> Result<Registration, LedgerError> {
        self.inner.register(name, accepted)
    }

    fn pending(&self) -> Result<Vec<PendingRun>, LedgerError> {
        if self.pending.replace(false) {
            return Err(LedgerError::Corrupt("pending run"));
        }
        self.inner.pending()
    }

    fn record_success(&self, succeeded: &OperationSucceeded) -> Result<(), LedgerError> {
        if self.success.get() == Some(succeeded.operation) {
            self.success.set(None);
            return Err(WRITE_FAILED);
        }
        self.inner.record_success(succeeded)
    }

    fn retry(&self, retried: &OperationRetried) -> Result<(), LedgerError> {
        if self.retry.get() == Some(retried.operation) {
            self.retry.set(None);
            return Err(WRITE_FAILED);
        }
        self.inner.retry(retried)
    }
}

/// Fails the first effect of each name in `fail`; records every performed run.
#[derive(Default)]
struct Scripted {
    fail: RefCell<Vec<&'static str>>,
    performed: RefCell<Vec<(String, RunId)>>,
}

impl Perform for Scripted {
    fn perform(&self, run: &PendingRun) -> Result<(), PerformFailed> {
        self.performed
            .borrow_mut()
            .push((run.name.to_string(), run.run));
        let mut fail = self.fail.borrow_mut();
        match fail.iter().position(|name| *name == run.name.as_str()) {
            Some(i) => {
                fail.remove(i);
                Err(PerformFailed("peer refused".into()))
            }
            None => Ok(()),
        }
    }
}

/// Registers `names` in order on a fresh ledger wrapped in [`FailOnce`].
fn failing(names: &[&str]) -> (State, FailOnce, Vec<(String, RunId)>) {
    let state = State::new();
    let ledger = FailOnce {
        inner: state.open(),
        pending: Cell::new(false),
        success: Cell::new(None),
        retry: Cell::new(None),
    };
    let runs = names
        .iter()
        .map(|text| (text.to_string(), accepted_run(start(&ledger.inner, text).1)))
        .collect();
    (state, ledger, runs)
}

fn pending_runs(ledger: &FailOnce) -> Vec<(String, RunId)> {
    ledger
        .pending()
        .unwrap()
        .into_iter()
        .map(|p| (p.name.to_string(), p.run))
        .collect()
}

#[test]
fn an_unreadable_listing_stops_the_pass_before_any_effect() {
    let (_state, ledger, runs) = failing(&["alpha", "bravo"]);
    ledger.pending.set(true);
    let effects = Scripted::default();
    let dispatch = DispatchPending::new(&ledger, &effects, &FixedClock);

    let Err(DispatchAborted {
        done,
        unrecorded: None,
        cause,
    }) = dispatch.dispatch()
    else {
        panic!("the pass did not stop at the listing");
    };
    assert!(
        matches!(cause, LedgerError::Corrupt("pending run")),
        "{cause:?}"
    );
    assert!(done.succeeded.is_empty() && done.failed.is_empty());
    assert!(effects.performed.borrow().is_empty());
    assert_eq!(pending_runs(&ledger), runs);

    // The next pass dispatches every run, under the runs they were accepted with.
    let done = dispatch.dispatch().unwrap();
    let accepted: Vec<RunId> = runs.iter().map(|r| r.1).collect();
    assert_eq!(done.succeeded, accepted);
    assert_eq!(effects.performed.take(), runs);
    assert!(pending_runs(&ledger).is_empty());
}

#[test]
fn an_unrecorded_success_stops_the_pass_and_repeats_under_the_same_run() {
    let (_state, ledger, runs) = failing(&["alpha", "bravo", "charlie", "delta"]);
    let [alpha, bravo, charlie, delta] = [0, 1, 2, 3].map(|i| runs[i].1);
    ledger
        .success
        .set(Some(OperationId::derive(&name("charlie"))));
    let effects = Scripted {
        fail: RefCell::new(vec!["bravo"]),
        ..Scripted::default()
    };
    let dispatch = DispatchPending::new(&ledger, &effects, &FixedClock);

    // Alpha succeeds, bravo fails and is retried, charlie's success is not recorded: the pass
    // stops there, reporting all three, and never reaches delta.
    let Err(DispatchAborted {
        done,
        unrecorded: Some(Unrecorded {
            run,
            effect: Ok(()),
        }),
        cause,
    }) = dispatch.dispatch()
    else {
        panic!("the pass did not stop at charlie");
    };
    assert_eq!(run, charlie);
    assert!(matches!(cause, LedgerError::Storage { .. }), "{cause:?}");
    assert_eq!(done.succeeded, [alpha]);
    assert_eq!(
        done.failed.iter().map(|(run, _)| *run).collect::<Vec<_>>(),
        [bravo]
    );
    let performed: Vec<RunId> = effects.performed.take().into_iter().map(|p| p.1).collect();
    assert_eq!(performed, [alpha, bravo, charlie]);
    let pending = pending_runs(&ledger);
    let bravo_retry = pending[0].1;
    assert_ne!(bravo_retry, bravo);
    assert_eq!(
        pending,
        [
            ("bravo".into(), bravo_retry),
            ("charlie".into(), charlie),
            ("delta".into(), delta)
        ]
    );

    // The next pass performs charlie again under the same run, then the rest, once each.
    let done = dispatch.dispatch().unwrap();
    assert_eq!(done.succeeded, [bravo_retry, charlie, delta]);
    assert!(done.failed.is_empty());
    let performed: Vec<RunId> = effects.performed.take().into_iter().map(|p| p.1).collect();
    assert_eq!(performed, [bravo_retry, charlie, delta]);
    assert!(pending_runs(&ledger).is_empty());
    let done = dispatch.dispatch().unwrap();
    assert!(done.succeeded.is_empty() && effects.performed.borrow().is_empty());
}

#[test]
fn an_unrecorded_retry_stops_the_pass_and_keeps_the_failed_run_pending() {
    let (_state, ledger, runs) = failing(&["alpha", "bravo", "charlie", "delta"]);
    let [alpha, bravo, charlie, delta] = [0, 1, 2, 3].map(|i| runs[i].1);
    ledger
        .retry
        .set(Some(OperationId::derive(&name("charlie"))));
    let effects = Scripted {
        fail: RefCell::new(vec!["bravo", "charlie"]),
        ..Scripted::default()
    };
    let dispatch = DispatchPending::new(&ledger, &effects, &FixedClock);

    // Charlie's effect fails and its fresh run is not recorded: the pass stops with both
    // failures, keeping charlie pending under its failed run, and never reaches delta.
    let Err(DispatchAborted {
        done,
        unrecorded: Some(Unrecorded {
            run,
            effect: Err(effect),
        }),
        cause,
    }) = dispatch.dispatch()
    else {
        panic!("the pass did not stop at charlie");
    };
    assert_eq!(run, charlie);
    assert_eq!(effect.to_string(), "effect failed: peer refused");
    assert!(matches!(cause, LedgerError::Storage { .. }), "{cause:?}");
    assert_eq!(done.succeeded, [alpha]);
    assert_eq!(
        done.failed.iter().map(|(run, _)| *run).collect::<Vec<_>>(),
        [bravo]
    );
    let pending = pending_runs(&ledger);
    let bravo_retry = pending[0].1;
    assert_ne!(bravo_retry, bravo);
    assert_eq!(
        pending,
        [
            ("bravo".into(), bravo_retry),
            ("charlie".into(), charlie),
            ("delta".into(), delta)
        ]
    );

    let done = dispatch.dispatch().unwrap();
    assert_eq!(done.succeeded, [bravo_retry, charlie, delta]);
    let performed: Vec<RunId> = effects.performed.take().into_iter().map(|p| p.1).collect();
    assert_eq!(
        performed,
        [alpha, bravo, charlie, bravo_retry, charlie, delta]
    );
    assert!(pending_runs(&ledger).is_empty());
    let done = dispatch.dispatch().unwrap();
    assert!(done.succeeded.is_empty() && effects.performed.borrow().is_empty());
}
