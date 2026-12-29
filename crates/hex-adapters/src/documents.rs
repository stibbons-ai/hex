//! Temporary Document bytes and metadata, independent of Intake and processing state.

use std::borrow::Cow;
use std::path::Path;

use hex_application::{Document, DocumentStore, DocumentStoreError, LedgerError, StoredDocument};
use hex_domain::{DocumentId, DocumentType, OccurredAt};
use rusqlite::{Connection, types::ValueRef};

use crate::control::euid;
use crate::ledger::{millis, open_exclusive, storage, text};
use crate::private_state::private_file;

pub const FILE: &str = "documents.sqlite";
const SCHEMA_VERSION: i64 = 1;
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

pub struct SqliteDocumentStore {
    connection: Connection,
}

impl SqliteDocumentStore {
    /// Opens or creates the store with an exclusive lock in the private state directory.
    pub fn open(dir: &Path) -> Result<Self, LedgerError> {
        let path = private_file(dir, FILE, euid())?;
        Ok(Self {
            connection: open_exclusive(&path, SCHEMA, SCHEMA_VERSION, None)?,
        })
    }

    fn read<T>(
        &self,
        document_id: DocumentId,
        during: &'static str,
        project: impl FnOnce(Document<'_>, OccurredAt) -> T,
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
            value => Some(Cow::Borrowed(text(value, "Document name")?)),
        };
        let bytes = column(2)?
            .as_blob()
            .map_err(|_| LedgerError::Corrupt("Document bytes"))?;
        let at = column(3)?
            .as_i64()
            .ok()
            .and_then(|n| u64::try_from(n).ok())
            .ok_or(LedgerError::Corrupt("Document storage time"))?;
        Ok(Some(project(
            Document {
                kind,
                name,
                bytes: Cow::Borrowed(bytes),
            },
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
        if inserted == 1 || self.read(id, during, |stored, _| stored == *document)? == Some(true) {
            Ok(())
        } else {
            Err(DocumentStoreError::Conflict)
        }
    }

    fn get(&self, id: DocumentId) -> Result<Option<StoredDocument>, LedgerError> {
        self.read(id, "read the Document", |document, stored_at| {
            StoredDocument {
                document: Document {
                    kind: document.kind,
                    name: document.name.map(|name| Cow::Owned(name.into_owned())),
                    bytes: Cow::Owned(document.bytes.into_owned()),
                },
                stored_at,
            }
        })
    }
}
