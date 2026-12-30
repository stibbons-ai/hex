//! Operation state in a SQLite file: current state plus an append-only event table.
//!
//! Identities are stored as their 16 UUID bytes; the column decides the type when read back,
//! and every read is validated again. One process at a time: the connection holds an
//! exclusive lock from opening until it is dropped, so a second service on the same file
//! fails with [`LedgerError::InUse`] instead of dispatching the same runs.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hex_application::{
    LedgerError, NewAttempt, OperationLedger, PendingRun, Registration, Retry, RunState, RunView,
    StorageCause,
};
use hex_domain::{
    EventId, FailureCause, IdError, OccurredAt, OperationAccepted, OperationFailed, OperationId,
    OperationName, OperationRetried, OperationState, OperationSucceeded, RunId,
};
use rusqlite::config::DbConfig;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, Row, Transaction, TransactionBehavior};

/// Schema version in `PRAGMA user_version`; another version is refused without ledger writes.
/// Version 1 (#85) had no terminal failures; only verification services ever wrote it.
const SCHEMA_VERSION: i64 = 2;

const SCHEMA: &str = "
CREATE TABLE operations (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    name TEXT NOT NULL UNIQUE,
    run BLOB NOT NULL UNIQUE CHECK (length(run) = 16),
    state TEXT NOT NULL CHECK (state IN ('pending', 'succeeded', 'failed')),
    -- Why the current run failed terminally; exactly on failed operations.
    cause TEXT CHECK (cause IN ('unauthorized', 'rejected')),
    CHECK ((state = 'failed') = (cause IS NOT NULL))
) STRICT;
CREATE TABLE operation_events (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    kind TEXT NOT NULL CHECK (kind IN ('accepted', 'retried', 'failed', 'succeeded')),
    operation BLOB NOT NULL REFERENCES operations (id),
    run BLOB NOT NULL CHECK (length(run) = 16),
    -- The run a `retried` event replaced; absent for every other kind. A run is replaced at
    -- most once, so a repeated manual retry finds the first one's new run.
    failed_run BLOB UNIQUE CHECK (length(failed_run) = 16),
    -- Why a `failed` event's run failed terminally; absent for every other kind.
    cause TEXT CHECK (cause IN ('unauthorized', 'rejected')),
    occurred_at INTEGER NOT NULL CHECK (occurred_at >= 0),
    CHECK ((kind = 'retried') = (failed_run IS NOT NULL)),
    CHECK ((kind = 'failed') = (cause IS NOT NULL))
) STRICT;
CREATE INDEX operation_events_by_run ON operation_events (run);
CREATE TRIGGER operation_events_never_change BEFORE UPDATE ON operation_events
BEGIN SELECT RAISE(ABORT, 'operation events are immutable'); END;
CREATE TRIGGER operation_events_never_vanish BEFORE DELETE ON operation_events
BEGIN SELECT RAISE(ABORT, 'operation events are immutable'); END;
PRAGMA user_version = 2;
";

/// The operation ledger in one SQLite file.
pub struct SqliteLedger {
    connection: Mutex<Connection>,
}

/// Classifies a SQLite failure by its result code alone; its message may quote stored data.
pub(crate) fn storage(during: &'static str) -> impl FnOnce(rusqlite::Error) -> LedgerError {
    move |e| {
        let cause = match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => return LedgerError::InUse,
            Some(ErrorCode::DiskFull) => StorageCause::Full,
            Some(ErrorCode::ReadOnly) => StorageCause::ReadOnly,
            Some(ErrorCode::PermissionDenied | ErrorCode::AuthorizationForStatementDenied) => {
                StorageCause::PermissionDenied
            }
            Some(ErrorCode::CannotOpen) => StorageCause::CannotOpen,
            Some(ErrorCode::SystemIoFailure) => StorageCause::Io,
            Some(ErrorCode::ConstraintViolation) => StorageCause::Constraint,
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => StorageCause::Damaged,
            _ => StorageCause::Other,
        };
        LedgerError::Storage { during, cause }
    }
}

type SchemaUpgrade = fn(&Connection) -> Result<(), LedgerError>;

/// Opens or creates the SQLite file at `path` and holds its exclusive lock for the connection's
/// lifetime. Creates `schema` only in a zero-byte version-zero file and applies `upgrade_v1`,
/// if supplied, after creation or on a version-one file. Both run in the exclusive transaction.
/// Otherwise accepts only the expected `version`. Refusal writes no database or WAL bytes,
/// though SQLite can roll back an interrupted rollback-journal transaction while opening.
pub(crate) fn open_exclusive(
    path: &Path,
    schema: &str,
    version: i64,
    upgrade_v1: Option<SchemaUpgrade>,
) -> Result<Connection, LedgerError> {
    open_exclusive_checked(path, schema, version, upgrade_v1.is_some(), |tx, found| {
        if let Some(upgrade) = upgrade_v1.filter(|_| matches!(found, 0 | 1)) {
            upgrade(tx)?;
        }
        Ok(())
    })
}

/// Opens and locks the state file as in [`open_exclusive`]. Runs `prepare` inside
/// the exclusive transaction for each accepted version, after creating `schema`
/// when needed. Accepts version one in addition to the current and empty versions
/// only when `accept_v1` is set.
pub(crate) fn open_exclusive_checked(
    path: &Path,
    schema: &str,
    version: i64,
    accept_v1: bool,
    prepare: impl FnOnce(&Transaction<'_>, i64) -> Result<(), LedgerError>,
) -> Result<Connection, LedgerError> {
    let connection = Connection::open(path).map_err(storage("open the state file"))?;
    // Refusing a file with an uncheckpointed WAL must not checkpoint it on close.
    // Even after a clean close, a WAL can contain committed data needed for backups.
    connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(storage("configure the state file"))?;
    connection
        .busy_timeout(Duration::ZERO)
        .and_then(|()| {
            connection.execute_batch(
                // `fullfsync`: on macOS a plain fsync leaves commits in the drive cache.
                "PRAGMA locking_mode = EXCLUSIVE;
                 PRAGMA synchronous = FULL;
                 PRAGMA fullfsync = ON;
                 PRAGMA foreign_keys = ON;",
            )
        })
        .map_err(storage("configure the state file"))?;
    // Auto-vacuum must be enabled before creating any tables. SQLite sets its
    // connection flags when preparing the pragma; stepping it can write the header.
    let empty = connection
        .pragma_query_one::<i64>(None, "page_count")
        .map_err(storage("read the state file size"))?
        == 0;
    let mut auto_vacuum = empty
        .then(|| connection.prepare("PRAGMA auto_vacuum = INCREMENTAL"))
        .transpose()
        .map_err(storage("configure the state file"))?;
    // A write transaction takes the exclusive lock, which then stays held.
    let tx = Transaction::new_unchecked(&connection, TransactionBehavior::Exclusive)
        .map_err(storage("lock the state file"))?;
    let found: i64 = tx
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(storage("read the schema version"))?;
    if found == 0 {
        // An empty schema can still have a database header; check after journal recovery.
        if std::fs::metadata(path)
            .map_err(|_| LedgerError::Storage {
                during: "inspect the state file",
                cause: StorageCause::Io,
            })?
            .len()
            != 0
        {
            return Err(LedgerError::UnsupportedSchema {
                found,
                expected: version,
            });
        }
        if let Some(pragma) = &mut auto_vacuum {
            pragma
                .execute([])
                .map_err(storage("configure the state file"))?;
        }
        tx.execute_batch(schema)
            .map_err(storage("create the schema"))?;
    }
    drop(auto_vacuum);
    if found != 0 && found != version && !(accept_v1 && found == 1) {
        return Err(LedgerError::UnsupportedSchema {
            found,
            expected: version,
        });
    }
    prepare(&tx, found)?;
    tx.commit().map_err(storage("open the schema"))?;
    Ok(connection)
}

impl SqliteLedger {
    /// Opens or creates the ledger at `path` and takes its exclusive lock. The caller keeps
    /// the file in a private directory.
    pub fn open(path: &Path) -> Result<Self, LedgerError> {
        Ok(Self {
            connection: Mutex::new(open_exclusive(path, SCHEMA, SCHEMA_VERSION, None)?),
        })
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        // A panic mid-transaction rolled it back when the transaction was dropped.
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn cause(value: ValueRef<'_>) -> Result<FailureCause, LedgerError> {
    FailureCause::parse(text(value, "failure cause")?).ok_or(LedgerError::Corrupt("failure cause"))
}

/// An operation's state from its `state` and `cause` columns.
fn state(
    text_value: ValueRef<'_>,
    cause_value: ValueRef<'_>,
) -> Result<OperationState, LedgerError> {
    match (text(text_value, "operation state")?, cause_value) {
        ("pending", ValueRef::Null) => Ok(OperationState::Pending),
        ("succeeded", ValueRef::Null) => Ok(OperationState::Succeeded),
        ("failed", value) => cause(value).map(OperationState::Failed),
        _ => Err(LedgerError::Corrupt("operation state")),
    }
}

/// The operation identity and name in columns `first` and `first + 1`, checked against each
/// other.
fn operation(
    row: &Row<'_>,
    first: usize,
    during: &'static str,
) -> Result<(OperationId, OperationName), LedgerError> {
    let column = |i| row.get_ref(i).map_err(storage(during));
    let operation = id(column(first)?, OperationId::from_bytes, "operation id")?;
    let name = OperationName::parse(text(column(first + 1)?, "operation name")?)
        .map_err(|_| LedgerError::Corrupt("operation name"))?;
    if OperationId::derive(&name) != operation {
        return Err(LedgerError::Corrupt("operation id"));
    }
    Ok((operation, name))
}

/// The first row `sql` finds for `run`, decoded.
fn first_row<T>(
    connection: &Connection,
    sql: &str,
    run: RunId,
    during: &'static str,
    decode: impl FnOnce(&Row<'_>) -> Result<T, LedgerError>,
) -> Result<Option<T>, LedgerError> {
    let mut statement = connection.prepare(sql).map_err(storage(during))?;
    let mut rows = statement.query([run.to_bytes()]).map_err(storage(during))?;
    rows.next()
        .map_err(storage(during))?
        .map(decode)
        .transpose()
}

/// What is known about `run`: it is its operation's current run, or it was replaced.
fn view(
    connection: &Connection,
    run: RunId,
    during: &'static str,
) -> Result<Option<RunView>, LedgerError> {
    let current = first_row(
        connection,
        "SELECT id, name, state, cause FROM operations WHERE run = ?1",
        run,
        during,
        |row| {
            let (operation, name) = operation(row, 0, during)?;
            let column = |i| row.get_ref(i).map_err(storage(during));
            let state = match state(column(2)?, column(3)?)? {
                OperationState::Pending => RunState::Pending,
                OperationState::Succeeded => RunState::Succeeded,
                OperationState::Failed(cause) => RunState::Failed(cause),
            };
            Ok(RunView {
                run,
                operation,
                name,
                state,
            })
        },
    )?;
    if current.is_some() {
        return Ok(current);
    }
    first_row(
        connection,
        "SELECT o.id, o.name, r.run, f.cause FROM operation_events r
         JOIN operations o ON o.id = r.operation
         LEFT JOIN operation_events f ON f.run = r.failed_run AND f.kind = 'failed'
         WHERE r.failed_run = ?1",
        run,
        during,
        |row| {
            let (operation, name) = operation(row, 0, during)?;
            let column = |i| row.get_ref(i).map_err(storage(during));
            let next = id(column(2)?, RunId::from_bytes, "run id")?;
            let cause = match column(3)? {
                ValueRef::Null => None,
                value => Some(cause(value)?),
            };
            Ok(RunView {
                run,
                operation,
                name,
                state: RunState::Retried { next, cause },
            })
        },
    )
}

pub(crate) fn millis(at: OccurredAt) -> Result<i64, LedgerError> {
    i64::try_from(at.unix_millis()).map_err(|_| LedgerError::Corrupt("occurrence time"))
}

/// A stored identity: a 16-byte BLOB holding a UUID of the column's type, else corruption.
pub(crate) fn id<T>(
    value: ValueRef<'_>,
    decode: fn([u8; 16]) -> Result<T, IdError>,
    what: &'static str,
) -> Result<T, LedgerError> {
    value
        .as_blob()
        .ok()
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .and_then(|bytes| decode(bytes).ok())
        .ok_or(LedgerError::Corrupt(what))
}

pub(crate) fn text<'a>(value: ValueRef<'a>, what: &'static str) -> Result<&'a str, LedgerError> {
    value.as_str().map_err(|_| LedgerError::Corrupt(what))
}

/// One event's columns: its id, operation, run, the run it replaced, the cause of its
/// terminal failure, and when it occurred.
type Event = (
    EventId,
    OperationId,
    RunId,
    Option<RunId>,
    Option<FailureCause>,
    OccurredAt,
);

/// Appends one immutable event within `tx`.
fn append_event(
    tx: &Transaction<'_>,
    during: &'static str,
    kind: &str,
    (id, operation, run, failed_run, cause, at): Event,
) -> Result<(), LedgerError> {
    tx.execute(
        "INSERT INTO operation_events (id, kind, operation, run, failed_run, cause, occurred_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        (
            id.to_bytes(),
            kind,
            operation.to_bytes(),
            run.to_bytes(),
            failed_run.map(RunId::to_bytes),
            cause.map(FailureCause::as_str),
            millis(at)?,
        ),
    )
    .map_err(storage(during))?;
    Ok(())
}

impl OperationLedger for SqliteLedger {
    fn register(
        &self,
        name: &OperationName,
        accepted: &OperationAccepted,
    ) -> Result<Registration, LedgerError> {
        let during = "register the operation";
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage(during))?;
        {
            let mut statement = tx
                .prepare("SELECT run, state, cause FROM operations WHERE id = ?1")
                .map_err(storage(during))?;
            let mut rows = statement
                .query([accepted.operation.to_bytes()])
                .map_err(storage(during))?;
            if let Some(row) = rows.next().map_err(storage(during))? {
                let column = |i| row.get_ref(i).map_err(storage(during));
                return Ok(Registration::Existing {
                    run: id(column(0)?, RunId::from_bytes, "run id")?,
                    state: state(column(1)?, column(2)?)?,
                });
            }
        }
        tx.execute(
            "INSERT INTO operations (id, name, run, state) VALUES (?1, ?2, ?3, 'pending')",
            (
                accepted.operation.to_bytes(),
                name.as_str(),
                accepted.run.to_bytes(),
            ),
        )
        .map_err(storage(during))?;
        let OperationAccepted {
            id,
            operation,
            run,
            at,
        } = *accepted;
        append_event(
            &tx,
            during,
            "accepted",
            (id, operation, run, None, None, at),
        )?;
        tx.commit().map_err(storage(during))?;
        Ok(Registration::Accepted { run: accepted.run })
    }

    fn pending(&self) -> Result<Vec<PendingRun>, LedgerError> {
        let during = "list pending runs";
        let connection = self.connection();
        let mut statement = connection
            .prepare("SELECT run, id, name FROM operations WHERE state = 'pending' ORDER BY rowid")
            .map_err(storage(during))?;
        let mut rows = statement.query([]).map_err(storage(during))?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next().map_err(storage(during))? {
            let column = |i| row.get_ref(i).map_err(storage(during));
            let run = id(column(0)?, RunId::from_bytes, "run id")?;
            let (operation, name) = operation(row, 1, during)?;
            pending.push(PendingRun {
                operation,
                run,
                name,
            });
        }
        Ok(pending)
    }

    fn record_success(&self, succeeded: &OperationSucceeded) -> Result<(), LedgerError> {
        let during = "record the success";
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage(during))?;
        let changed = tx
            .execute(
                "UPDATE operations SET state = 'succeeded'
                 WHERE id = ?1 AND run = ?2 AND state = 'pending'",
                (succeeded.operation.to_bytes(), succeeded.run.to_bytes()),
            )
            .map_err(storage(during))?;
        if changed != 1 {
            return Err(LedgerError::NotPending);
        }
        let OperationSucceeded {
            id,
            operation,
            run,
            at,
        } = *succeeded;
        append_event(
            &tx,
            during,
            "succeeded",
            (id, operation, run, None, None, at),
        )?;
        tx.commit().map_err(storage(during))
    }

    fn retry(&self, retried: &OperationRetried) -> Result<(), LedgerError> {
        let during = "retry the run";
        let OperationRetried {
            id,
            operation,
            failed,
            run,
            at,
        } = *retried;
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage(during))?;
        let changed = tx
            .execute(
                "UPDATE operations SET run = ?3
                 WHERE id = ?1 AND run = ?2 AND state = 'pending'",
                (operation.to_bytes(), failed.to_bytes(), run.to_bytes()),
            )
            .map_err(storage(during))?;
        if changed != 1 {
            return Err(LedgerError::NotPending);
        }
        append_event(
            &tx,
            during,
            "retried",
            (id, operation, run, Some(failed), None, at),
        )?;
        tx.commit().map_err(storage(during))
    }

    fn record_failure(&self, failed: &OperationFailed) -> Result<(), LedgerError> {
        let during = "record the failure";
        let OperationFailed {
            id,
            operation,
            run,
            cause,
            at,
        } = *failed;
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage(during))?;
        let changed = tx
            .execute(
                "UPDATE operations SET state = 'failed', cause = ?3
                 WHERE id = ?1 AND run = ?2 AND state = 'pending'",
                (operation.to_bytes(), run.to_bytes(), cause.as_str()),
            )
            .map_err(storage(during))?;
        if changed != 1 {
            return Err(LedgerError::NotPending);
        }
        append_event(
            &tx,
            during,
            "failed",
            (id, operation, run, None, Some(cause), at),
        )?;
        tx.commit().map_err(storage(during))
    }

    fn failed(&self, after: Option<RunId>, limit: usize) -> Result<Vec<RunView>, LedgerError> {
        let during = "list failed runs";
        let connection = self.connection();
        let mut statement = connection
            .prepare(
                "SELECT run, id, name, cause FROM operations
                 WHERE state = 'failed' AND run > ?1 ORDER BY run LIMIT ?2",
            )
            .map_err(storage(during))?;
        // No run is all zero bytes (a UUIDv7 has version bits), so that bound lists every run.
        let after = after.map_or([0; 16], RunId::to_bytes);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut rows = statement.query((after, limit)).map_err(storage(during))?;
        let mut failed = Vec::new();
        while let Some(row) = rows.next().map_err(storage(during))? {
            let column = |i| row.get_ref(i).map_err(storage(during));
            let run = id(column(0)?, RunId::from_bytes, "run id")?;
            let (operation, name) = operation(row, 1, during)?;
            failed.push(RunView {
                run,
                operation,
                name,
                state: RunState::Failed(cause(column(3)?)?),
            });
        }
        Ok(failed)
    }

    fn run(&self, run: RunId) -> Result<Option<RunView>, LedgerError> {
        view(&self.connection(), run, "inspect the run")
    }

    fn retry_failed(&self, failed: RunId, next: &NewAttempt) -> Result<Retry, LedgerError> {
        let during = "retry the failed run";
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage(during))?;
        let Some(found) = view(&tx, failed, during)? else {
            return Ok(Retry::Unknown);
        };
        let operation = found.operation;
        match found.state {
            RunState::Retried { next, .. } => {
                return Ok(Retry::AlreadyRetried {
                    operation,
                    run: next,
                });
            }
            RunState::Pending => return Ok(Retry::Pending),
            RunState::Succeeded => return Ok(Retry::Succeeded),
            RunState::Failed(_) => {}
        }
        tx.execute(
            "UPDATE operations SET run = ?2, state = 'pending', cause = NULL WHERE id = ?1",
            (operation.to_bytes(), next.run.to_bytes()),
        )
        .map_err(storage(during))?;
        append_event(
            &tx,
            during,
            "retried",
            (next.id, operation, next.run, Some(failed), None, next.at),
        )?;
        tx.commit().map_err(storage(during))?;
        Ok(Retry::Accepted {
            operation,
            run: next.run,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits_are_flushed_through_the_drive_cache() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = SqliteLedger::open(&dir.path().join("hex.sqlite")).unwrap();
        let connection = ledger.connection();
        let pragma = |name: &str| -> i64 {
            connection
                .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(pragma("fullfsync"), 1);
        assert_eq!(pragma("synchronous"), 2, "FULL");
    }

    #[test]
    fn a_full_store_is_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = SqliteLedger::open(&dir.path().join("hex.sqlite")).unwrap();
        // Raised to the current size: the file cannot grow.
        ledger
            .connection()
            .execute_batch("PRAGMA max_page_count = 1")
            .unwrap();
        let full = (0..1000).find_map(|i| {
            let name = OperationName::parse(&format!("op-{i}")).unwrap();
            let accepted = OperationAccepted {
                id: EventId::generate(),
                operation: OperationId::derive(&name),
                run: RunId::generate(),
                at: OccurredAt::from_unix_millis(0),
            };
            ledger.register(&name, &accepted).err()
        });
        assert!(
            matches!(
                full,
                Some(LedgerError::Storage {
                    during: "register the operation",
                    cause: StorageCause::Full,
                })
            ),
            "{full:?}"
        );
    }
}
