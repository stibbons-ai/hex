//! Delivery outcomes in a SQLite file: each accepted delivery's exact raw email with its
//! Intake, each refused delivery's failure, and an append-only event table.
//!
//! An outcome and its event commit in one transaction, so stored bytes without their
//! Intake, or the reverse, never exist. A source and delivery have at most one outcome. Like
//! the operation ledger, one process at a time holds the file's exclusive lock.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use hex_application::{IntakeStore, IntakeWork, LedgerError, PendingIntakeRow, Recorded};
use hex_domain::{
    AcceptanceFailed, Category, EventId, IntakeAccepted, IntakeFailure, IntakeId, IntakeState,
    MailDelivery, MailSource, OccurredAt, Refusal, RunId, Uid, UidValidity,
};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, Transaction, TransactionBehavior};

use crate::control::euid;
use crate::ledger::{id, millis, open_exclusive, storage, text};
use crate::private_state::private_file;

/// The file's name inside the state directory.
pub const FILE: &str = "intake.sqlite";

const SCHEMA_VERSION: i64 = 2;

const SCHEMA: &str = "
CREATE TABLE intakes (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    -- The current attempt; a retry (#86) replaces it.
    run BLOB NOT NULL UNIQUE CHECK (length(run) = 16),
    state TEXT NOT NULL CHECK (state IN ('pending')),
    source TEXT NOT NULL,
    uid_validity INTEGER NOT NULL CHECK (uid_validity BETWEEN 1 AND 4294967295),
    uid INTEGER NOT NULL CHECK (uid BETWEEN 1 AND 4294967295),
    category TEXT NOT NULL CHECK (category IN ('ER')),
    raw BLOB NOT NULL,
    accepted_at INTEGER NOT NULL CHECK (accepted_at >= 0),
    UNIQUE (source, uid_validity, uid)
) STRICT;
CREATE TABLE acceptance_failures (
    run BLOB PRIMARY KEY CHECK (length(run) = 16),
    source TEXT NOT NULL,
    uid_validity INTEGER NOT NULL CHECK (uid_validity BETWEEN 1 AND 4294967295),
    uid INTEGER NOT NULL CHECK (uid BETWEEN 1 AND 4294967295),
    cause TEXT NOT NULL CHECK (cause IN ('too-large')),
    size INTEGER NOT NULL CHECK (size >= 0),
    size_limit INTEGER NOT NULL CHECK (size_limit >= 0),
    failed_at INTEGER NOT NULL CHECK (failed_at >= 0),
    UNIQUE (source, uid_validity, uid)
) STRICT;
CREATE TABLE intake_events (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    kind TEXT NOT NULL CHECK (kind IN ('accepted', 'refused')),
    -- The Intake an `accepted` event registered; absent for `refused`.
    intake BLOB REFERENCES intakes (id),
    run BLOB NOT NULL CHECK (length(run) = 16),
    occurred_at INTEGER NOT NULL CHECK (occurred_at >= 0),
    CHECK ((kind = 'accepted') = (intake IS NOT NULL))
) STRICT;
CREATE TRIGGER intake_events_never_change BEFORE UPDATE ON intake_events
BEGIN SELECT RAISE(ABORT, 'intake events are immutable'); END;
CREATE TRIGGER intake_events_never_vanish BEFORE DELETE ON intake_events
BEGIN SELECT RAISE(ABORT, 'intake events are immutable'); END;
PRAGMA user_version = 1;
";

const UPGRADE_V1: &str = "
ALTER TABLE intakes DROP COLUMN state;
ALTER TABLE intakes ADD COLUMN state TEXT NOT NULL DEFAULT 'pending'
    CHECK (state IN ('pending', 'extracted', 'failed'));
ALTER TABLE intakes ADD COLUMN cause TEXT
    CHECK (cause IN ('no-documents', 'unreadable-email'))
    CHECK ((state = 'failed') = (cause IS NOT NULL));
CREATE INDEX pending_intakes ON intakes(state) WHERE state = 'pending';
PRAGMA user_version = 2;
";

/// A stored accepted delivery: its Intake state and exact raw email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredIntake {
    pub id: IntakeId,
    /// The Intake's current attempt.
    pub run: RunId,
    pub delivery: MailDelivery,
    pub category: Category,
    pub state: IntakeState,
    pub raw: Vec<u8>,
}

/// A stored refused delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredFailure {
    pub run: RunId,
    pub delivery: MailDelivery,
    pub refusal: Refusal,
}

/// Delivery outcomes in `<state directory>/intake.sqlite`.
pub struct SqliteIntakeStore {
    connection: Mutex<Connection>,
}

impl SqliteIntakeStore {
    /// Opens or creates the store in `dir`, which must be a real directory owned by this
    /// account with no group or other access, and takes its exclusive lock.
    pub fn open(dir: &Path) -> Result<Self, LedgerError> {
        Self::open_as(dir, euid())
    }

    /// [`Self::open`] for the account `owner`; only tests name another.
    fn open_as(dir: &Path, owner: u32) -> Result<Self, LedgerError> {
        let path = private_file(dir, FILE, owner)?;
        Ok(Self {
            connection: Mutex::new(open_exclusive(
                &path,
                SCHEMA,
                SCHEMA_VERSION,
                Some(UPGRADE_V1),
            )?),
        })
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Every accepted delivery of `source` with its raw email, oldest first.
    pub fn intakes(&self, source: &MailSource) -> Result<Vec<StoredIntake>, LedgerError> {
        let during = "list intakes";
        let connection = self.connection();
        let mut statement = connection
            .prepare(
                "SELECT run, uid_validity, uid, category, raw, id, state, cause FROM intakes
                 WHERE source = ?1 ORDER BY rowid",
            )
            .map_err(storage(during))?;
        let mut rows = statement
            .query([source.as_str()])
            .map_err(storage(during))?;
        let mut found = Vec::new();
        while let Some(row) = rows.next().map_err(storage(during))? {
            let column = |i| row.get_ref(i).map_err(storage(during));
            found.push(StoredIntake {
                id: id(column(5)?, IntakeId::from_bytes, "intake id")?,
                run: id(column(0)?, RunId::from_bytes, "run id")?,
                delivery: delivery(row, 1, during)?,
                category: category(column(3)?)?,
                state: state(column(6)?, column(7)?)?,
                raw: raw_email(column(4)?)?,
            });
        }
        Ok(found)
    }

    /// Every refused delivery of `source`, oldest first.
    pub fn failures(&self, source: &MailSource) -> Result<Vec<StoredFailure>, LedgerError> {
        let during = "list acceptance failures";
        let connection = self.connection();
        let mut statement = connection
            .prepare(
                "SELECT run, uid_validity, uid, cause, size, size_limit FROM acceptance_failures
                 WHERE source = ?1 ORDER BY rowid",
            )
            .map_err(storage(during))?;
        let mut rows = statement
            .query([source.as_str()])
            .map_err(storage(during))?;
        let mut found = Vec::new();
        while let Some(row) = rows.next().map_err(storage(during))? {
            let column = |i| row.get_ref(i).map_err(storage(during));
            found.push(StoredFailure {
                run: id(column(0)?, RunId::from_bytes, "run id")?,
                delivery: delivery(row, 1, during)?,
                refusal: refusal(column(3)?, column(4)?, column(5)?)?,
            });
        }
        Ok(found)
    }
}

fn raw_email(value: ValueRef<'_>) -> Result<Vec<u8>, LedgerError> {
    value
        .as_blob()
        .map(<[u8]>::to_vec)
        .map_err(|_| LedgerError::Corrupt("raw email"))
}

fn state(state: ValueRef<'_>, cause: ValueRef<'_>) -> Result<IntakeState, LedgerError> {
    match (text(state, "Intake state")?, cause) {
        ("pending", ValueRef::Null) => Ok(IntakeState::Pending),
        ("extracted", ValueRef::Null) => Ok(IntakeState::Extracted),
        ("failed", cause) => match text(cause, "Intake failure cause")? {
            "no-documents" => Ok(IntakeState::Failed(IntakeFailure::NoDocuments)),
            "unreadable-email" => Ok(IntakeState::Failed(IntakeFailure::UnreadableEmail)),
            _ => Err(LedgerError::Corrupt("Intake failure cause")),
        },
        _ => Err(LedgerError::Corrupt("Intake state")),
    }
}

fn category(value: ValueRef<'_>) -> Result<Category, LedgerError> {
    Category::parse(text(value, "category")?).map_err(|_| LedgerError::Corrupt("category"))
}

fn size(value: ValueRef<'_>) -> Result<u64, LedgerError> {
    value
        .as_i64()
        .ok()
        .and_then(|n| u64::try_from(n).ok())
        .ok_or(LedgerError::Corrupt("email size"))
}

fn bytes_i64(n: u64) -> Result<i64, LedgerError> {
    i64::try_from(n).map_err(|_| LedgerError::Corrupt("email size"))
}

/// The delivery in columns `first` (UIDVALIDITY) and `first + 1` (UID).
fn delivery(
    row: &Row<'_>,
    first: usize,
    during: &'static str,
) -> Result<MailDelivery, LedgerError> {
    let number = |i, what| -> Result<u32, LedgerError> {
        row.get_ref(i)
            .map_err(storage(during))?
            .as_i64()
            .ok()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(LedgerError::Corrupt(what))
    };
    Ok(MailDelivery {
        validity: UidValidity::new(number(first, "uid validity")?)
            .ok_or(LedgerError::Corrupt("uid validity"))?,
        uid: Uid::new(number(first + 1, "uid")?).ok_or(LedgerError::Corrupt("uid"))?,
    })
}

/// The delivery's outcome as seen within `tx`.
fn recorded(
    tx: &Connection,
    source: &MailSource,
    delivery: MailDelivery,
    during: &'static str,
) -> Result<Option<Recorded>, LedgerError> {
    let key = (source.as_str(), delivery.validity.get(), delivery.uid.get());
    let mut accepted = tx
        .prepare(
            "SELECT id, run, category FROM intakes
             WHERE source = ?1 AND uid_validity = ?2 AND uid = ?3",
        )
        .map_err(storage(during))?;
    let mut rows = accepted.query(key).map_err(storage(during))?;
    if let Some(row) = rows.next().map_err(storage(during))? {
        let column = |i| row.get_ref(i).map_err(storage(during));
        return Ok(Some(Recorded::Accepted {
            intake: id(column(0)?, IntakeId::from_bytes, "intake id")?,
            run: id(column(1)?, RunId::from_bytes, "run id")?,
            category: category(column(2)?)?,
        }));
    }
    let mut failed = tx
        .prepare(
            "SELECT run, cause, size, size_limit FROM acceptance_failures
             WHERE source = ?1 AND uid_validity = ?2 AND uid = ?3",
        )
        .map_err(storage(during))?;
    let mut rows = failed.query(key).map_err(storage(during))?;
    let Some(row) = rows.next().map_err(storage(during))? else {
        return Ok(None);
    };
    let column = |i| row.get_ref(i).map_err(storage(during));
    Ok(Some(Recorded::Failed {
        run: id(column(0)?, RunId::from_bytes, "run id")?,
        refusal: refusal(column(1)?, column(2)?, column(3)?)?,
    }))
}

/// A stored refusal from its cause, size and limit columns.
fn refusal(
    cause: ValueRef<'_>,
    stored_size: ValueRef<'_>,
    limit: ValueRef<'_>,
) -> Result<Refusal, LedgerError> {
    match text(cause, "failure cause")? {
        "too-large" => Ok(Refusal::TooLarge {
            size: size(stored_size)?,
            limit: size(limit)?,
        }),
        _ => Err(LedgerError::Corrupt("failure cause")),
    }
}

fn append_event(
    tx: &Transaction<'_>,
    during: &'static str,
    kind: &str,
    intake: Option<IntakeId>,
    (id, run, at): (EventId, RunId, OccurredAt),
) -> Result<(), LedgerError> {
    tx.execute(
        "INSERT INTO intake_events (id, kind, intake, run, occurred_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (
            id.to_bytes(),
            kind,
            intake.map(IntakeId::to_bytes),
            run.to_bytes(),
            millis(at)?,
        ),
    )
    .map_err(storage(during))?;
    Ok(())
}

impl SqliteIntakeStore {
    /// Runs `insert` and appends its event in one transaction, unless the delivery already has
    /// an outcome, which is returned instead.
    fn record(
        &self,
        during: &'static str,
        source: &MailSource,
        delivery: MailDelivery,
        insert: impl FnOnce(&Transaction<'_>) -> Result<Recorded, LedgerError>,
    ) -> Result<Recorded, LedgerError> {
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage(during))?;
        if let Some(earlier) = recorded(&tx, source, delivery, during)? {
            return Ok(earlier);
        }
        let new = insert(&tx)?;
        tx.commit().map_err(storage(during))?;
        Ok(new)
    }
}

impl IntakeStore for SqliteIntakeStore {
    fn recorded(
        &self,
        source: &MailSource,
        delivery: MailDelivery,
    ) -> Result<Option<Recorded>, LedgerError> {
        recorded(&self.connection(), source, delivery, "read the delivery")
    }

    fn accept(
        &self,
        source: &MailSource,
        accepted: &IntakeAccepted,
        raw: &[u8],
    ) -> Result<Recorded, LedgerError> {
        let during = "accept the email";
        let IntakeAccepted {
            id,
            intake,
            run,
            delivery,
            category,
            at,
        } = *accepted;
        self.record(during, source, delivery, |tx| {
            tx.execute(
                "INSERT INTO intakes
                     (id, run, state, source, uid_validity, uid, category, raw, accepted_at)
                 VALUES (?1, ?2, 'pending', ?3, ?4, ?5, ?6, ?7, ?8)",
                (
                    intake.to_bytes(),
                    run.to_bytes(),
                    source.as_str(),
                    delivery.validity.get(),
                    delivery.uid.get(),
                    category.as_str(),
                    raw,
                    millis(at)?,
                ),
            )
            .map_err(storage(during))?;
            append_event(tx, during, "accepted", Some(intake), (id, run, at))?;
            Ok(Recorded::Accepted {
                intake,
                run,
                category,
            })
        })
    }

    fn refuse(
        &self,
        source: &MailSource,
        failed: &AcceptanceFailed,
    ) -> Result<Recorded, LedgerError> {
        let during = "record the acceptance failure";
        let AcceptanceFailed {
            id,
            run,
            delivery,
            refusal,
            at,
        } = *failed;
        let Refusal::TooLarge { size, limit } = refusal;
        self.record(during, source, delivery, |tx| {
            tx.execute(
                "INSERT INTO acceptance_failures
                     (run, source, uid_validity, uid, cause, size, size_limit, failed_at)
                 VALUES (?1, ?2, ?3, ?4, 'too-large', ?5, ?6, ?7)",
                (
                    run.to_bytes(),
                    source.as_str(),
                    delivery.validity.get(),
                    delivery.uid.get(),
                    bytes_i64(size)?,
                    bytes_i64(limit)?,
                    millis(at)?,
                ),
            )
            .map_err(storage(during))?;
            append_event(tx, during, "refused", None, (id, run, at))?;
            Ok(Recorded::Failed { run, refusal })
        })
    }
}

impl SqliteIntakeStore {
    fn record_extraction(
        &self,
        id: IntakeId,
        run: RunId,
        state: &str,
        cause: Option<&str>,
    ) -> Result<(), LedgerError> {
        let changed = self.connection().execute(
            "UPDATE intakes SET state = ?3, cause = ?4 WHERE id = ?1 AND run = ?2 AND state = 'pending'",
            (id.to_bytes(), run.to_bytes(), state, cause),
        ).map_err(storage("record extraction"))?;
        if changed != 1 {
            return Err(LedgerError::NotPending);
        }
        Ok(())
    }
}

impl IntakeWork for SqliteIntakeStore {
    fn last_pending(&self) -> Result<i64, LedgerError> {
        self.connection()
            .query_row(
                "SELECT coalesce((SELECT rowid FROM intakes
                 WHERE state = 'pending' ORDER BY rowid DESC LIMIT 1), 0)",
                [],
                |row| row.get(0),
            )
            .map_err(storage("list pending Intakes"))
    }

    fn next_pending(&self, after: i64) -> Result<Option<PendingIntakeRow>, LedgerError> {
        let during = "list pending Intakes";
        let connection = self.connection();
        let mut statement = connection
            .prepare(
                "SELECT rowid, id FROM intakes
                 WHERE state = 'pending' AND rowid > ?1 ORDER BY rowid LIMIT 1",
            )
            .map_err(storage(during))?;
        let mut rows = statement.query([after]).map_err(storage(during))?;
        let Some(row) = rows.next().map_err(storage(during))? else {
            return Ok(None);
        };
        let position = row.get(0).map_err(storage(during))?;
        let intake = row
            .get_ref(1)
            .map_err(storage(during))
            .and_then(|value| id(value, IntakeId::from_bytes, "intake id"));
        Ok(Some((position, intake)))
    }

    fn load_pending(&self, intake: IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError> {
        let during = "load pending Intake";
        let connection = self.connection();
        let mut statement = connection
            .prepare("SELECT run, raw FROM intakes WHERE id = ?1 AND state = 'pending'")
            .map_err(storage(during))?;
        let mut rows = statement
            .query([intake.to_bytes()])
            .map_err(storage(during))?;
        let Some(row) = rows.next().map_err(storage(during))? else {
            return Ok(None);
        };
        Ok(Some((
            id(
                row.get_ref(0).map_err(storage(during))?,
                RunId::from_bytes,
                "run id",
            )?,
            raw_email(row.get_ref(1).map_err(storage(during))?)?,
        )))
    }

    fn record_extracted(&self, id: IntakeId, run: RunId) -> Result<(), LedgerError> {
        self.record_extraction(id, run, "extracted", None)
    }

    fn record_failed(
        &self,
        id: IntakeId,
        run: RunId,
        cause: IntakeFailure,
    ) -> Result<(), LedgerError> {
        let cause = match cause {
            IntakeFailure::NoDocuments => "no-documents",
            IntakeFailure::UnreadableEmail => "unreadable-email",
        };
        self.record_extraction(id, run, "failed", Some(cause))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use crate::private_state::trusted_above;

    use super::*;

    #[test]
    fn a_private_directory_of_another_account_holds_no_store() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let err = SqliteIntakeStore::open_as(dir.path(), euid().wrapping_add(1))
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            "cannot use the state directory (it must be yours, mode 700): permission denied"
        );
        assert!(!dir.path().join(FILE).exists());
        assert!(SqliteIntakeStore::open_as(dir.path(), euid()).is_ok());
    }

    #[test]
    fn only_directories_of_this_account_or_root_are_trusted_above_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = fs::canonicalize(dir.path()).unwrap().join("state");
        fs::create_dir(&state).unwrap();
        assert!(trusted_above(&state, euid()));
        // The temporary directory above `state` belongs to this account, not to that one.
        assert!(!trusted_above(&state, euid().wrapping_add(1)));
    }
}
