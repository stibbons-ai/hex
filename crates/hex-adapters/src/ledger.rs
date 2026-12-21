//! Operation state in a SQLite file: current state plus an append-only event table.
//!
//! Identities are stored as their 16 UUID bytes; the column decides the type when read back,
//! and every read is validated again. One process at a time: the connection holds an
//! exclusive lock from opening until it is dropped, so a second service on the same file
//! fails with [`LedgerError::InUse`] instead of dispatching the same runs.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hex_application::{LedgerError, OperationLedger, PendingRun, Registration, StorageCause};
use hex_domain::{
    EventId, IdError, OccurredAt, OperationAccepted, OperationId, OperationName, OperationRetried,
    OperationState, OperationSucceeded, RunId,
};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

/// Schema version in `PRAGMA user_version`; a file with another version is refused unchanged.
const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE operations (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    name TEXT NOT NULL UNIQUE,
    run BLOB NOT NULL UNIQUE CHECK (length(run) = 16),
    state TEXT NOT NULL CHECK (state IN ('pending', 'succeeded'))
) STRICT;
CREATE TABLE operation_events (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    kind TEXT NOT NULL CHECK (kind IN ('accepted', 'retried', 'succeeded')),
    operation BLOB NOT NULL REFERENCES operations (id),
    run BLOB NOT NULL CHECK (length(run) = 16),
    -- The failed run a `retried` event replaced; absent for every other kind.
    failed_run BLOB CHECK (length(failed_run) = 16),
    occurred_at INTEGER NOT NULL CHECK (occurred_at >= 0),
    CHECK ((kind = 'retried') = (failed_run IS NOT NULL))
) STRICT;
CREATE TRIGGER operation_events_never_change BEFORE UPDATE ON operation_events
BEGIN SELECT RAISE(ABORT, 'operation events are immutable'); END;
CREATE TRIGGER operation_events_never_vanish BEFORE DELETE ON operation_events
BEGIN SELECT RAISE(ABORT, 'operation events are immutable'); END;
PRAGMA user_version = 1;
";

/// The operation ledger in one SQLite file.
pub struct SqliteLedger {
    connection: Mutex<Connection>,
}

/// Classifies a SQLite failure by its result code alone; its message may quote stored data.
fn storage(during: &'static str) -> impl FnOnce(rusqlite::Error) -> LedgerError {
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

impl SqliteLedger {
    /// Opens or creates the ledger at `path` and takes its exclusive lock. The caller keeps
    /// the file in a private directory.
    pub fn open(path: &Path) -> Result<Self, LedgerError> {
        let connection = Connection::open(path).map_err(storage("open the state file"))?;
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
        let ledger = Self {
            connection: Mutex::new(connection),
        };
        {
            let mut connection = ledger.connection();
            // A write transaction takes the exclusive lock, which then stays held.
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Exclusive)
                .map_err(storage("lock the state file"))?;
            let version: i64 = tx
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .map_err(storage("read the schema version"))?;
            match version {
                0 => tx
                    .execute_batch(SCHEMA)
                    .map_err(storage("create the schema"))?,
                SCHEMA_VERSION => {}
                found => {
                    return Err(LedgerError::UnsupportedSchema {
                        found,
                        expected: SCHEMA_VERSION,
                    });
                }
            }
            tx.commit().map_err(storage("create the schema"))?;
        }
        Ok(ledger)
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        // A panic mid-transaction rolled it back when the transaction was dropped.
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn state(text: &str) -> Result<OperationState, LedgerError> {
    match text {
        "pending" => Ok(OperationState::Pending),
        "succeeded" => Ok(OperationState::Succeeded),
        _ => Err(LedgerError::Corrupt("operation state")),
    }
}

fn millis(at: OccurredAt) -> Result<i64, LedgerError> {
    i64::try_from(at.unix_millis()).map_err(|_| LedgerError::Corrupt("occurrence time"))
}

/// A stored identity: a 16-byte BLOB holding a UUID of the column's type, else corruption.
fn id<T>(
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

fn text<'a>(value: ValueRef<'a>, what: &'static str) -> Result<&'a str, LedgerError> {
    value.as_str().map_err(|_| LedgerError::Corrupt(what))
}

/// Appends one immutable event within `tx`.
fn append_event(
    tx: &Transaction<'_>,
    during: &'static str,
    kind: &str,
    (id, operation, run, failed_run, at): (EventId, OperationId, RunId, Option<RunId>, OccurredAt),
) -> Result<(), LedgerError> {
    tx.execute(
        "INSERT INTO operation_events (id, kind, operation, run, failed_run, occurred_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        (
            id.to_bytes(),
            kind,
            operation.to_bytes(),
            run.to_bytes(),
            failed_run.map(RunId::to_bytes),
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
                .prepare("SELECT run, state FROM operations WHERE id = ?1")
                .map_err(storage(during))?;
            let mut rows = statement
                .query([accepted.operation.to_bytes()])
                .map_err(storage(during))?;
            if let Some(row) = rows.next().map_err(storage(during))? {
                let column = |i| row.get_ref(i).map_err(storage(during));
                return Ok(Registration::Existing {
                    run: id(column(0)?, RunId::from_bytes, "run id")?,
                    state: state(text(column(1)?, "operation state")?)?,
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
        append_event(&tx, during, "accepted", (id, operation, run, None, at))?;
        tx.commit().map_err(storage(during))?;
        Ok(Registration::Accepted { run: accepted.run })
    }

    fn pending(&self) -> Result<Vec<PendingRun>, LedgerError> {
        let during = "list pending runs";
        let connection = self.connection();
        let mut statement = connection
            .prepare("SELECT id, run, name FROM operations WHERE state = 'pending' ORDER BY rowid")
            .map_err(storage(during))?;
        let mut rows = statement.query([]).map_err(storage(during))?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next().map_err(storage(during))? {
            let column = |i| row.get_ref(i).map_err(storage(during));
            let operation = id(column(0)?, OperationId::from_bytes, "operation id")?;
            let run = id(column(1)?, RunId::from_bytes, "run id")?;
            let name = OperationName::parse(text(column(2)?, "operation name")?)
                .map_err(|_| LedgerError::Corrupt("operation name"))?;
            if OperationId::derive(&name) != operation {
                return Err(LedgerError::Corrupt("operation id"));
            }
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
        append_event(&tx, during, "succeeded", (id, operation, run, None, at))?;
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
            (id, operation, run, Some(failed), at),
        )?;
        tx.commit().map_err(storage(during))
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
