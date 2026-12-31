//! Temporary Document bytes and metadata, independent of Intake and processing state.

use std::borrow::Cow;
use std::path::Path;

use hex_application::{
    Document, DocumentExpired, DocumentReadError, DocumentStore, DocumentStoreError, LedgerError,
    StorageCause, StoredDocument,
};
use hex_domain::{DocumentId, DocumentType, OccurredAt};
use rusqlite::{Connection, types::ValueRef};

use crate::control::euid;
use crate::ledger::{millis, open_exclusive, storage, text};
use crate::private_state::private_file;

pub const FILE: &str = "documents.sqlite";
const SCHEMA_VERSION: i64 = 2;
const SCHEMA: &str = "
CREATE TABLE documents (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    mime TEXT NOT NULL CHECK (mime IN ('application/pdf', 'image/jpeg', 'image/png',
        'image/gif', 'image/webp', 'image/heic', 'image/heif', 'image/tiff', 'image/bmp')),
    name TEXT,
    bytes BLOB NOT NULL,
    stored_at INTEGER NOT NULL CHECK (stored_at >= 0)
) STRICT;
PRAGMA user_version = 1;
";

// v1 could leave stale copies of bytes inside live pages. Enabling `secure_delete` does not scrub
// them retroactively, so the table is rebuilt. `SELECT *` would let SQLite copy the table raw,
// skipping the CHECKs.
const UPGRADE_V1: &str = "
PRAGMA secure_delete = ON;
CREATE TABLE documents_v2 (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    mime TEXT NOT NULL CHECK (mime IN ('application/pdf', 'image/jpeg', 'image/png',
        'image/gif', 'image/webp', 'image/heic', 'image/heif', 'image/tiff', 'image/bmp')),
    name TEXT,
    bytes BLOB NOT NULL,
    stored_at INTEGER NOT NULL CHECK (stored_at >= 0)
) STRICT;
INSERT INTO documents_v2 SELECT id, mime, name, bytes, stored_at FROM documents;
DROP TABLE documents;
ALTER TABLE documents_v2 RENAME TO documents;
ALTER TABLE documents ALTER COLUMN bytes DROP NOT NULL; -- NULL once expired
PRAGMA user_version = 2;
";

fn upgrade_v1(connection: &Connection) -> Result<(), LedgerError> {
    let during = "upgrade the schema";
    // STRICT coerces before checking types, so copying alone can hide corruption.
    let intact = connection
        .query_row("PRAGMA integrity_check(1)", [], |row| {
            Ok(row.get_ref(0)? == ValueRef::Text(b"ok"))
        })
        .map_err(storage(during))?;
    if !intact {
        return Err(LedgerError::Storage {
            during,
            cause: StorageCause::Damaged,
        });
    }
    connection
        .execute_batch(UPGRADE_V1)
        .map_err(storage(during))
}

pub struct SqliteDocumentStore {
    connection: Connection,
}

impl SqliteDocumentStore {
    /// Opens or creates the store with an exclusive lock in the private state directory.
    pub fn open(dir: &Path) -> Result<Self, LedgerError> {
        let path = private_file(dir, FILE, euid())?;
        let connection = open_exclusive(&path, SCHEMA, SCHEMA_VERSION, Some(upgrade_v1))?;
        // Truncate the rollback journal and keep SQLite's temporary data off disk.
        // Clearing stale cell copies in live pages with secure_delete requires SQLite 3.55.0.
        connection
            .execute_batch(
                "PRAGMA journal_mode = TRUNCATE;
                 PRAGMA secure_delete = ON;
                 PRAGMA temp_store = MEMORY;",
            )
            .map_err(storage("configure the Document store"))?;
        Ok(Self { connection })
    }

    fn read<T>(
        &self,
        document_id: DocumentId,
        during: &'static str,
        project: impl FnOnce(DocumentType, Option<&str>, Option<&[u8]>, OccurredAt) -> T,
    ) -> Result<Option<T>, LedgerError> {
        let mut statement = self
            .connection
            .prepare("SELECT mime, name, bytes, stored_at FROM documents WHERE id = ?1")
            .map_err(storage(during))?;
        let mut rows = statement
            .query([document_id.to_bytes()])
            .map_err(storage(during))?;
        let Some(row) = rows.next().map_err(storage(during))? else {
            return Ok(None);
        };
        let column = |i| row.get_ref(i).map_err(storage(during));
        let kind = DocumentType::parse(text(column(0)?, "Document type")?)
            .ok_or(LedgerError::Corrupt("Document type"))?;
        let name = match column(1)? {
            ValueRef::Null => None,
            value => Some(text(value, "Document name")?),
        };
        let bytes = match column(2)? {
            ValueRef::Null => None,
            ValueRef::Blob(bytes) => Some(bytes),
            _ => return Err(LedgerError::Corrupt("Document bytes")),
        };
        let at = column(3)?
            .as_i64()
            .ok()
            .and_then(|n| u64::try_from(n).ok())
            .ok_or(LedgerError::Corrupt("Document storage time"))?;
        Ok(Some(project(
            kind,
            name,
            bytes,
            OccurredAt::from_unix_millis(at),
        )))
    }
}

impl DocumentStore for SqliteDocumentStore {
    fn put(
        &self,
        id: DocumentId,
        document: &Document<'_>,
        at: OccurredAt,
    ) -> Result<(), DocumentStoreError> {
        let during = "store the Document";
        let inserted = self.connection.execute(
            "INSERT INTO documents (id, mime, name, bytes, stored_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO NOTHING",
            (id.to_bytes(), document.kind.as_mime(), document.name.as_deref(), document.bytes.as_ref(), millis(at)?),
        ).map_err(storage(during))?;
        if inserted == 1
            || self.read(id, during, |kind, name, bytes, _| {
                kind == document.kind
                    && name == document.name.as_deref()
                    && bytes.is_none_or(|bytes| bytes == document.bytes.as_ref())
            })? == Some(true)
        {
            Ok(())
        } else {
            Err(DocumentStoreError::Conflict)
        }
    }

    fn get(&self, id: DocumentId) -> Result<Option<StoredDocument>, DocumentReadError> {
        self.read(id, "read the Document", |kind, name, bytes, stored_at| {
            let bytes = bytes.ok_or(DocumentReadError::Expired(DocumentExpired {
                document: id,
                stored_at,
            }))?;
            Ok(StoredDocument {
                document: Document {
                    kind,
                    name: name.map(|name| Cow::Owned(name.to_owned())),
                    bytes: Cow::Owned(bytes.to_vec()),
                },
                stored_at,
            })
        })
        .map_err(DocumentReadError::Storage)?
        .transpose()
    }

    fn purge_through(&self, cutoff: OccurredAt) -> Result<usize, LedgerError> {
        let during = "expire Document bytes";
        // One transaction: a failed vacuum must not lose the count of purged Documents.
        let tx = self
            .connection
            .unchecked_transaction()
            .map_err(storage(during))?;
        // Deleting first frees pages holding inline bytes; rewriting in place leaves them live.
        // Stage only metadata, excluding rows that STRICT could coerce or reject on reinsertion.
        tx.execute(
            "CREATE TEMP TABLE expired AS
             SELECT rowid AS document_rowid, id, mime, name, stored_at FROM documents
             WHERE stored_at BETWEEN 0 AND ?1
               AND typeof(stored_at) = 'integer'
               AND typeof(id) = 'blob'
               AND typeof(mime) = 'text'
               AND typeof(name) IN ('null', 'text')
               AND typeof(bytes) = 'blob'",
            [millis(cutoff)?],
        )
        .map_err(storage(during))?;
        tx.execute(
            "DELETE FROM documents WHERE rowid IN (SELECT document_rowid FROM temp.expired)",
            [],
        )
        .map_err(storage(during))?;

        // Preserve existing id and mime values even if they violate a CHECK.
        tx.execute_batch("PRAGMA ignore_check_constraints = ON")
            .map_err(storage(during))?;
        let reinserted = tx.execute(
            "INSERT INTO documents (id, mime, name, bytes, stored_at)
             SELECT id, mime, name, NULL, stored_at FROM temp.expired",
            [],
        );
        tx.execute_batch("PRAGMA ignore_check_constraints = OFF")
            .map_err(storage(during))?;
        let purged = reinserted.map_err(storage(during))?;
        tx.execute_batch("DROP TABLE temp.expired")
            .map_err(storage(during))?;

        // SQLite returns a row per reclaimed page; execute_batch steps only once.
        tx.pragma_query(None, "incremental_vacuum", |_| Ok(()))
            .map_err(storage("reclaim expired Document space"))?;
        tx.commit().map_err(storage(during))?;
        Ok(purged)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use hex_domain::{IntakeId, PartPosition};

    use super::*;

    #[test]
    fn purge_does_not_copy_document_bytes_into_temporary_storage() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        assert_eq!(
            store
                .connection
                .pragma_query_one::<i64>(None, "temp_store")
                .unwrap(),
            2
        );
        assert_eq!(
            store
                .connection
                .query_row(
                    "SELECT sqlite_compileoption_used('TEMP_STORE=0')",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );

        let id = DocumentId::derive(IntakeId::derive(b"document"), PartPosition::new(0));
        let at = OccurredAt::from_unix_millis(42);
        let document = Document {
            kind: DocumentType::Pdf,
            name: None,
            bytes: vec![0xA5; 1024 * 1024].into(),
        };
        store.put(id, &document, at).unwrap();

        // Leave room for metadata, but not a copy of the Document bytes.
        assert_eq!(
            store
                .connection
                .query_row("PRAGMA temp.max_page_count = 8", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            8
        );
        assert_eq!(store.purge_through(at).unwrap(), 1);
        assert!(matches!(
            store.get(id),
            Err(DocumentReadError::Expired(e)) if e.document == id && e.stored_at == at
        ));
    }

    #[test]
    fn successful_purge_restores_checks() {
        assert_purge_restores_checks(false);
    }

    #[test]
    fn refused_reinsert_restores_checks() {
        assert_purge_restores_checks(true);
    }

    fn assert_purge_restores_checks(refuse: bool) {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(SCHEMA).unwrap();
        upgrade_v1(&connection).unwrap();
        connection
            .execute_batch(
                "INSERT INTO documents VALUES (zeroblob(16), 'application/pdf', NULL, X'01', 42)",
            )
            .unwrap();
        if refuse {
            connection
                .execute_batch(
                    "CREATE TRIGGER reject_reinsert BEFORE INSERT ON documents
                     WHEN NEW.bytes IS NULL
                     BEGIN SELECT RAISE(ABORT, 'refused tombstone'); END;",
                )
                .unwrap();
        }
        let store = SqliteDocumentStore { connection };
        let result = store.purge_through(OccurredAt::from_unix_millis(42));
        if refuse {
            assert!(matches!(
                result,
                Err(LedgerError::Storage {
                    during: "expire Document bytes",
                    cause: StorageCause::Constraint,
                })
            ));
        } else {
            assert_eq!(result.unwrap(), 1);
        }
        assert_eq!(
            store
                .connection
                .pragma_query_one::<i64>(None, "ignore_check_constraints")
                .unwrap(),
            0
        );
    }

    #[test]
    fn a_refused_begin_keeps_due_bytes_and_retry_reports_the_purge() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(SCHEMA).unwrap();
        upgrade_v1(&connection).unwrap();
        let store = SqliteDocumentStore { connection };
        let id = DocumentId::derive(IntakeId::derive(b"document"), PartPosition::new(0));
        let at = OccurredAt::from_unix_millis(42);
        let document = Document {
            kind: DocumentType::Pdf,
            name: None,
            bytes: b"due Document bytes".as_slice().into(),
        };
        store.put(id, &document, at).unwrap();
        let transaction = store.connection.unchecked_transaction().unwrap();
        let error = store.purge_through(at).unwrap_err();
        assert!(
            matches!(
                error,
                LedgerError::Storage {
                    during: "expire Document bytes",
                    cause: StorageCause::Other,
                }
            ),
            "{error:?}"
        );
        assert!(store.get(id).unwrap().unwrap().document == document);
        transaction.rollback().unwrap();
        assert_eq!(store.purge_through(at).unwrap(), 1);
        assert!(matches!(store.get(id), Err(DocumentReadError::Expired(_))));
    }
}
