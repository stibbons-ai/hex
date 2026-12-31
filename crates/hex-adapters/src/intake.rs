//! Delivery outcomes in a SQLite file: each Intake's original raw email, its repeat
//! deliveries, each refused delivery's failure, and an append-only event table.
//!
//! New Intakes and refusals commit with their events; repeat deliveries only link to an Intake.
//! A source and delivery have at most one outcome. One process holds the file's exclusive lock.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use hex_application::{IntakeStore, IntakeWork, LedgerError, PendingIntakeRow, Recorded};
use hex_domain::{
    AcceptanceFailed, Category, DocumentConsumer, DocumentId, DocumentReceived, EventId,
    IntakeAccepted, IntakeFailure, IntakeId, IntakeState, MailDelivery, MailSource, OccurredAt,
    Refusal, RunId, Uid, UidValidity,
};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, Transaction, TransactionBehavior};

use crate::control::euid;
use crate::ledger::{id, millis, open_exclusive, storage, text};
use crate::private_state::private_file;

/// The file's name inside the state directory.
pub const FILE: &str = "intake.sqlite";

const SCHEMA_VERSION: i64 = 4;

const SCHEMA: &str = "
CREATE TABLE intakes (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    -- The current attempt; a retry (#86) replaces it.
    run BLOB NOT NULL UNIQUE CHECK (length(run) = 16),
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'extracted', 'failed')),
    cause TEXT CHECK (cause IN ('no-documents', 'unreadable-email'))
        CHECK ((state = 'failed') = (cause IS NOT NULL)),
    source TEXT NOT NULL,
    uid_validity INTEGER NOT NULL CHECK (uid_validity BETWEEN 1 AND 4294967295),
    uid INTEGER NOT NULL CHECK (uid BETWEEN 1 AND 4294967295),
    category TEXT NOT NULL CHECK (category IN ('ER')),
    raw BLOB,
    accepted_at INTEGER NOT NULL CHECK (accepted_at >= 0),
    CHECK ((state = 'extracted') = (raw IS NULL)),
    UNIQUE (source, uid_validity, uid)
) STRICT;
CREATE INDEX pending_intakes ON intakes(state) WHERE state = 'pending';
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
CREATE TABLE repeat_deliveries (
    source TEXT NOT NULL,
    uid_validity INTEGER NOT NULL CHECK (uid_validity BETWEEN 1 AND 4294967295),
    uid INTEGER NOT NULL CHECK (uid BETWEEN 1 AND 4294967295),
    intake BLOB NOT NULL REFERENCES intakes (id),
    recorded_at INTEGER NOT NULL CHECK (recorded_at >= 0),
    PRIMARY KEY (source, uid_validity, uid)
) STRICT;
CREATE TRIGGER intake_events_never_change BEFORE UPDATE ON intake_events
BEGIN SELECT RAISE(ABORT, 'intake events are immutable'); END;
CREATE TRIGGER intake_events_never_vanish BEFORE DELETE ON intake_events
BEGIN SELECT RAISE(ABORT, 'intake events are immutable'); END;
CREATE TABLE document_events (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    document BLOB NOT NULL UNIQUE CHECK (length(document) = 16),
    intake BLOB NOT NULL REFERENCES intakes (id),
    occurred_at INTEGER NOT NULL CHECK (occurred_at >= 0)
) STRICT;
CREATE TRIGGER document_events_never_change BEFORE UPDATE ON document_events
BEGIN SELECT RAISE(ABORT, 'document events are immutable'); END;
CREATE TRIGGER document_events_never_vanish BEFORE DELETE ON document_events
BEGIN SELECT RAISE(ABORT, 'document events are immutable'); END;
CREATE TABLE document_handoffs (
    document BLOB NOT NULL REFERENCES document_events (document),
    consumer TEXT NOT NULL CHECK (consumer IN ('filing', 'forwarding')),
    PRIMARY KEY (document, consumer)
) STRICT;
PRAGMA user_version = 4;
";

/// A stored Intake with its original delivery and, until extraction succeeds, its raw email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredIntake {
    pub id: IntakeId,
    /// The Intake's current attempt.
    pub run: RunId,
    pub delivery: MailDelivery,
    pub category: Category,
    pub state: IntakeState,
    pub raw: Option<Vec<u8>>,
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
        let connection =
            open_exclusive(&path, SCHEMA, SCHEMA_VERSION, None).map_err(|error| match error {
                LedgerError::UnsupportedSchema {
                    found: found @ (1..=3),
                    expected,
                } => LedgerError::ObsoleteIntakeSchema { found, expected },
                other => other,
            })?;
        // An exclusive connection can retain a rollback journal. Truncate it at commit.
        // Clearing stale copies in live pages with secure_delete requires SQLite 3.55.0.
        // REPLACE fires the event delete triggers only with recursive triggers enabled.
        connection
            .execute_batch(
                "PRAGMA journal_mode = TRUNCATE;
                 PRAGMA secure_delete = ON;
                 PRAGMA recursive_triggers = ON;",
            )
            .map_err(storage("configure the Intake store"))?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Every Intake first accepted from `source`, oldest first.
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
                raw: match column(4)? {
                    ValueRef::Null => None,
                    value => Some(raw_email(value)?),
                },
            });
        }
        Ok(found)
    }

    /// Every Document event and its registered consumers, in registration order.
    pub fn document_handoffs(
        &self,
    ) -> Result<Vec<(DocumentReceived, Vec<DocumentConsumer>)>, LedgerError> {
        let during = "list Document handoffs";
        let connection = self.connection();
        let mut statement = connection
            .prepare(
                "SELECT e.document, e.id, e.intake, e.occurred_at, h.consumer
                 FROM document_events AS e LEFT JOIN document_handoffs AS h USING (document)
                 ORDER BY e.rowid, h.consumer",
            )
            .map_err(storage(during))?;
        let mut rows = statement.query([]).map_err(storage(during))?;
        let mut found: Vec<(DocumentReceived, Vec<DocumentConsumer>)> = Vec::new();
        while let Some(row) = rows.next().map_err(storage(during))? {
            let column = |i| row.get_ref(i).map_err(storage(during));
            let document = id(column(0)?, DocumentId::from_bytes, "document id")?;
            if found
                .last()
                .is_none_or(|(event, _)| event.document != document)
            {
                let at = column(3)?
                    .as_i64()
                    .ok()
                    .and_then(|n| u64::try_from(n).ok())
                    .ok_or(LedgerError::Corrupt("occurrence time"))?;
                found.push((
                    DocumentReceived {
                        document,
                        id: id(column(1)?, EventId::from_bytes, "event id")?,
                        intake: id(column(2)?, IntakeId::from_bytes, "intake id")?,
                        at: OccurredAt::from_unix_millis(at),
                    },
                    Vec::new(),
                ));
            }
            let value = column(4)?;
            if value == ValueRef::Null {
                continue;
            }
            let token = text(value, "Document consumer")?;
            let consumer = DocumentConsumer::ALL
                .into_iter()
                .find(|consumer| consumer.as_str() == token)
                .ok_or(LedgerError::Corrupt("Document consumer"))?;
            found.last_mut().unwrap().1.push(consumer);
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
            "SELECT id, run, category, 0 FROM intakes
             WHERE source = ?1 AND uid_validity = ?2 AND uid = ?3
             UNION ALL
             SELECT i.id, i.run, i.category, 1 FROM repeat_deliveries AS r
             JOIN intakes AS i ON i.id = r.intake
             WHERE r.source = ?1 AND r.uid_validity = ?2 AND r.uid = ?3",
        )
        .map_err(storage(during))?;
    let mut rows = accepted.query(key).map_err(storage(during))?;
    if let Some(row) = rows.next().map_err(storage(during))? {
        let column = |i| row.get_ref(i).map_err(storage(during));
        return Ok(Some(Recorded::Accepted {
            intake: id(column(0)?, IntakeId::from_bytes, "intake id")?,
            run: id(column(1)?, RunId::from_bytes, "run id")?,
            category: category(column(2)?)?,
            repeat: row.get(3).map_err(storage(during))?,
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
    /// Returns an existing delivery outcome or runs `insert` in one transaction.
    /// `insert` appends its own event where due; a repeat delivery has none.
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
            id: event_id,
            intake,
            run,
            delivery,
            category: new_category,
            at,
        } = *accepted;
        self.record(during, source, delivery, |tx| {
            let mut known = tx
                .prepare("SELECT run, category FROM intakes WHERE id = ?1")
                .map_err(storage(during))?;
            let mut rows = known.query([intake.to_bytes()]).map_err(storage(during))?;
            if let Some(row) = rows.next().map_err(storage(during))? {
                let run = id(
                    row.get_ref(0).map_err(storage(during))?,
                    RunId::from_bytes,
                    "run id",
                )?;
                let category = category(row.get_ref(1).map_err(storage(during))?)?;
                tx.execute(
                    "INSERT INTO repeat_deliveries VALUES (?1, ?2, ?3, ?4, ?5)",
                    (
                        source.as_str(),
                        delivery.validity.get(),
                        delivery.uid.get(),
                        intake.to_bytes(),
                        millis(at)?,
                    ),
                )
                .map_err(storage(during))?;
                return Ok(Recorded::Accepted {
                    intake,
                    run,
                    category,
                    repeat: true,
                });
            }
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
                    new_category.as_str(),
                    raw,
                    millis(at)?,
                ),
            )
            .map_err(storage(during))?;
            append_event(tx, during, "accepted", Some(intake), (event_id, run, at))?;
            Ok(Recorded::Accepted {
                intake,
                run,
                category: new_category,
                repeat: false,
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

    fn hand_off(&self, received: &DocumentReceived) -> Result<(), LedgerError> {
        let during = "register Document handoffs";
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage(during))?;
        let document = received.document.to_bytes();
        tx.execute(
            "INSERT INTO document_events (id, document, intake, occurred_at)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (document) DO NOTHING",
            (
                received.id.to_bytes(),
                document,
                received.intake.to_bytes(),
                millis(received.at)?,
            ),
        )
        .map_err(storage(during))?;
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO document_handoffs (document, consumer)
                     VALUES (?1, ?2) ON CONFLICT (document, consumer) DO NOTHING",
                )
                .map_err(storage(during))?;
            for consumer in DocumentConsumer::ALL {
                insert
                    .execute((document, consumer.as_str()))
                    .map_err(storage(during))?;
            }
        }
        tx.commit().map_err(storage(during))
    }

    fn record_extracted(&self, id: IntakeId, run: RunId) -> Result<(), LedgerError> {
        let during = "record extraction";
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage(during))?;
        let changed = tx
            .execute(
                "UPDATE intakes SET state = 'extracted', raw = NULL
                 WHERE id = ?1 AND run = ?2 AND state = 'pending'",
                (id.to_bytes(), run.to_bytes()),
            )
            .map_err(storage(during))?;
        if changed != 1 {
            return Err(LedgerError::NotPending);
        }
        // SQLite returns a row per reclaimed page; execute_batch steps only once.
        tx.pragma_query(None, "incremental_vacuum", |_| Ok(()))
            .map_err(storage("reclaim released Intake space"))?;
        tx.commit().map_err(storage(during))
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
        let changed = self
            .connection()
            .execute(
                "UPDATE intakes SET state = 'failed', cause = ?3
                 WHERE id = ?1 AND run = ?2 AND state = 'pending'",
                (id.to_bytes(), run.to_bytes(), cause),
            )
            .map_err(storage("record failed extraction"))?;
        if changed != 1 {
            return Err(LedgerError::NotPending);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use hex_domain::PartPosition;

    use super::*;

    #[test]
    fn replacing_events_cannot_change_the_original_rows() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let source = MailSource::new("hex", "imap.example.com", 993);
        let raw = b"private email";
        let accepted = IntakeAccepted {
            id: EventId::generate(),
            intake: IntakeId::derive(raw),
            run: RunId::generate(),
            delivery: MailDelivery {
                validity: UidValidity::new(1).unwrap(),
                uid: Uid::new(1).unwrap(),
            },
            category: Category::Er,
            at: OccurredAt::from_unix_millis(1),
        };
        store.accept(&source, &accepted, raw).unwrap();
        let received = DocumentReceived {
            id: EventId::generate(),
            document: DocumentId::derive(accepted.intake, PartPosition::new(1)),
            intake: accepted.intake,
            at: OccurredAt::from_unix_millis(2),
        };
        store.hand_off(&received).unwrap();

        {
            let db = store.connection();
            let document_replace = db.execute(
                "INSERT OR REPLACE INTO document_events
                 SELECT ?1, document, intake, 99 FROM document_events",
                [EventId::generate().to_bytes()],
            );
            let intake_replace = db.execute(
                "INSERT OR REPLACE INTO intake_events
                 SELECT id, kind, intake, run, 99 FROM intake_events",
                [],
            );
            assert!(
                document_replace.is_err() && intake_replace.is_err(),
                "REPLACE must refuse both events: {document_replace:?}, {intake_replace:?}"
            );
            let acceptance: (Vec<u8>, i64) = db
                .query_row("SELECT id, occurred_at FROM intake_events", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .unwrap();
            assert_eq!(acceptance, (accepted.id.to_bytes().to_vec(), 1));
        }
        assert_eq!(
            store.document_handoffs().unwrap(),
            [(received, DocumentConsumer::ALL.to_vec())]
        );
    }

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
}
