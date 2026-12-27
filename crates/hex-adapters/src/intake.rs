//! Delivery outcomes in a SQLite file: each accepted delivery's exact raw email with its
//! pending Intake, each refused delivery's failure, and an append-only event table.
//!
//! An outcome and its event commit in one transaction, so stored bytes without their pending
//! Intake, or the reverse, never exist. A source and delivery have at most one outcome. Like
//! the operation ledger, one process at a time holds the file's exclusive lock.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use hex_application::{IntakeStore, LedgerError, Recorded, StorageCause};
use hex_domain::{
    AcceptanceFailed, Category, EventId, IntakeAccepted, IntakeId, MailDelivery, MailSource,
    OccurredAt, Refusal, RunId, Uid, UidValidity,
};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, Transaction, TransactionBehavior};

use crate::control::euid;
use crate::ledger::{id, millis, open_exclusive, storage, text};

/// The file's name inside the state directory.
pub const FILE: &str = "intake.sqlite";

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE intakes (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    -- The current attempt; a retry (#86) replaces it.
    run BLOB NOT NULL UNIQUE CHECK (length(run) = 16),
    -- Completion (#89) adds its state.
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

/// A stored accepted delivery: its pending Intake work and exact raw email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredIntake {
    pub id: IntakeId,
    /// The Intake's current attempt.
    pub run: RunId,
    pub delivery: MailDelivery,
    pub category: Category,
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
        let private = |cause| LedgerError::Storage {
            during: "use the state directory (it must be yours, mode 700)",
            cause,
        };
        let is_private = |dir: &Path| {
            let meta = fs::symlink_metadata(dir).map_err(|_| private(StorageCause::CannotOpen))?;
            if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o077 != 0 {
                return Err(private(StorageCause::PermissionDenied));
            }
            Ok(())
        };
        is_private(dir)?;
        // SQLite opens the file, and its journal, by name: use a name only this account or
        // root can redirect, without symlinks, below directories no other account may change.
        let dir = fs::canonicalize(dir).map_err(|_| private(StorageCause::CannotOpen))?;
        is_private(&dir)?;
        if !trusted_above(&dir, owner) {
            return Err(LedgerError::Storage {
                during: "use the state directory (every directory above it must be yours or \
                         root's and writable by no one else, unless sticky like /tmp)",
                cause: StorageCause::PermissionDenied,
            });
        }
        let path = dir.join(FILE);
        // Created private before SQLite opens it, which would follow the umask.
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|_| private(StorageCause::CannotOpen))?;
        Ok(Self {
            connection: Mutex::new(open_exclusive(&path, SCHEMA, SCHEMA_VERSION)?),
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
                "SELECT run, uid_validity, uid, category, raw, id FROM intakes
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
                raw: column(4)?
                    .as_blob()
                    .map_err(|_| LedgerError::Corrupt("raw email"))?
                    .to_vec(),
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

/// Whether no account but `owner` and root can rename or replace any directory above the
/// absolute, symlink-free `dir`: each belongs to one of them and is writable by no one else,
/// or is sticky (like /tmp), where others cannot rename or remove what is not theirs.
fn trusted_above(dir: &Path, owner: u32) -> bool {
    dir.ancestors().skip(1).all(|ancestor| {
        fs::symlink_metadata(ancestor).is_ok_and(|meta| {
            (meta.uid() == owner || meta.uid() == 0)
                && (meta.mode() & 0o022 == 0 || meta.mode() & u32::from(libc::S_ISVTX) != 0)
        })
    })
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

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
