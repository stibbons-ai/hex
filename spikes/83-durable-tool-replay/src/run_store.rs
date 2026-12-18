//! `RunControl` over a SQLite file: the effect owner. Each call is one `BEGIN IMMEDIATE`
//! transaction that logs the call and creates the retry Run only if its operation identity
//! has none yet (`UNIQUE`), so a repeated call for the same failed Run returns the Run the
//! first one created.
//! `retry_calls` keeps every committed call, `runs` only the effects.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::application::{
    ControlUnavailable, OperationId, RetryOutcome, RetryRun, RunControl, RunId,
};
use crate::halt::Halt;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS runs (
    id BLOB PRIMARY KEY,
    work TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    status TEXT NOT NULL,
    retry_of BLOB,
    operation BLOB UNIQUE
);
CREATE TABLE IF NOT EXISTS retry_calls (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    operation BLOB NOT NULL,
    failed BLOB NOT NULL,
    retry BLOB
);";

pub struct SqliteRuns {
    path: PathBuf,
    /// Test-only crash cuts around the commit.
    halt: Option<Halt>,
}

fn open(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, flags)?;
    // WAL: a commit survives a process kill in any synchronous mode. FULL adds a WAL sync per
    // commit for OS crash and power loss; on macOS only partly: without `PRAGMA fullfsync`,
    // `fsync` leaves the drive cache unflushed.
    db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;")?;
    Ok(db)
}

/// Only `seed_failed` creates a store; everything else fails on a missing file.
fn open_existing(path: &Path) -> rusqlite::Result<Connection> {
    open(
        path,
        OpenFlags::default().difference(OpenFlags::SQLITE_OPEN_CREATE),
    )
}

impl SqliteRuns {
    pub fn new(path: impl Into<PathBuf>, halt: Option<Halt>) -> Self {
        Self {
            path: path.into(),
            halt,
        }
    }

    /// Creates the store if missing and adds a failed first Run of `work`. A Run that already
    /// has this ID is kept unchanged, even with a different `work`.
    pub fn seed_failed(&self, run: RunId, work: &str) -> rusqlite::Result<()> {
        let db = open(&self.path, OpenFlags::default())?;
        db.execute_batch(SCHEMA)?;
        db.execute(
            "INSERT OR IGNORE INTO runs (id, work, attempt, status) VALUES (?1, ?2, 1, 'failed')",
            params![run.uuid(), work],
        )?;
        Ok(())
    }

    fn retry_tx(&self, operation: OperationId, failed: RunId) -> rusqlite::Result<RetryOutcome> {
        let mut db = open_existing(&self.path)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT id, attempt, retry_of FROM runs WHERE operation = ?1",
                params![operation.uuid()],
                |row| {
                    Ok((
                        row.get::<_, Uuid>(0)?,
                        row.get::<_, u32>(1)?,
                        RunId::from_uuid(row.get(2)?),
                    ))
                },
            )
            .optional()?;
        let outcome = match existing {
            Some((retry, attempt, retried)) if retried == failed => {
                RetryOutcome::Started(RetryRun {
                    failed,
                    retry: RunId::from_uuid(retry),
                    attempt,
                })
            }
            Some((_, _, retried)) => RetryOutcome::OperationReused { retried },
            None => {
                let work = tx
                    .query_row(
                        "SELECT work FROM runs WHERE id = ?1 AND status = 'failed'",
                        params![failed.uuid()],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?;
                match work {
                    None => RetryOutcome::NotRetryable,
                    Some(work) => {
                        let attempt: u32 = tx.query_row(
                            "SELECT MAX(attempt) + 1 FROM runs WHERE work = ?1",
                            params![work],
                            |row| row.get(0),
                        )?;
                        let retry = RunId::from_uuid(Uuid::now_v7());
                        tx.execute(
                            "INSERT INTO runs (id, work, attempt, status, retry_of, operation)
                             VALUES (?1, ?2, ?3, 'pending', ?4, ?5)",
                            params![retry.uuid(), work, attempt, failed.uuid(), operation.uuid()],
                        )?;
                        RetryOutcome::Started(RetryRun {
                            failed,
                            retry,
                            attempt,
                        })
                    }
                }
            }
        };
        let retry = match outcome {
            RetryOutcome::Started(run) => Some(run.retry.uuid()),
            RetryOutcome::NotRetryable | RetryOutcome::OperationReused { .. } => None,
        };
        tx.execute(
            "INSERT INTO retry_calls (operation, failed, retry) VALUES (?1, ?2, ?3)",
            params![operation.uuid(), failed.uuid(), retry],
        )?;
        tx.commit()?;
        Ok(outcome)
    }
}

impl RunControl for SqliteRuns {
    fn retry(
        &self,
        operation: OperationId,
        failed: RunId,
    ) -> Result<RetryOutcome, ControlUnavailable> {
        Halt::BeforeEffect.park_if_hit(self.halt);
        let outcome = self
            .retry_tx(operation, failed)
            .map_err(|_| ControlUnavailable)?;
        Halt::AfterEffect.park_if_hit(self.halt);
        Ok(outcome)
    }
}

/// One `runs` row, for evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub id: RunId,
    pub work: String,
    pub attempt: u32,
    pub status: String,
    pub retry_of: Option<RunId>,
    pub operation: Option<OperationId>,
}

/// One committed call of `retry`, deduplicated or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRow {
    pub operation: OperationId,
    pub failed: RunId,
    pub retry: Option<RunId>,
}

/// Every Run and every committed call, in insertion order; empty lists if the file is absent.
pub fn snapshot(path: &Path) -> rusqlite::Result<(Vec<RunRow>, Vec<CallRow>)> {
    if !path.exists() {
        return Ok((Vec::new(), Vec::new()));
    }
    let db = open_existing(path)?;
    let runs = db
        .prepare("SELECT id, work, attempt, status, retry_of, operation FROM runs ORDER BY rowid")?
        .query_map([], |row| {
            Ok(RunRow {
                id: RunId::from_uuid(row.get(0)?),
                work: row.get(1)?,
                attempt: row.get(2)?,
                status: row.get(3)?,
                retry_of: row.get::<_, Option<Uuid>>(4)?.map(RunId::from_uuid),
                operation: row.get::<_, Option<Uuid>>(5)?.map(OperationId::from_uuid),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let calls = db
        .prepare("SELECT operation, failed, retry FROM retry_calls ORDER BY seq")?
        .query_map([], |row| {
            Ok(CallRow {
                operation: OperationId::from_uuid(row.get(0)?),
                failed: RunId::from_uuid(row.get(1)?),
                retry: row.get::<_, Option<Uuid>>(2)?.map(RunId::from_uuid),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((runs, calls))
}
