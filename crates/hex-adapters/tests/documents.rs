use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt, symlink};
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

use hex_adapters::documents::{FILE, SqliteDocumentStore};
use hex_application::{
    Document, DocumentExpired, DocumentReadError, DocumentStore, DocumentStoreError, LedgerError,
    StorageCause,
};
use hex_domain::{DocumentId, DocumentType, IntakeId, OccurredAt, PartPosition};

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn document_id(part: u32) -> DocumentId {
    DocumentId::derive(
        "intake_01890a5d-ac96-774b-bcce-b302099a8057"
            .parse::<IntakeId>()
            .unwrap(),
        PartPosition::new(part),
    )
}

#[test]
fn reopening_and_replaying_keeps_first_metadata_bytes_and_time() {
    let dir = private_dir();
    let id = document_id(0);
    let document = Document {
        kind: DocumentType::Pdf,
        name: Some("  résumé #1.pdf  ".into()),
        bytes: b"%PDF-1.7\0\xff".as_slice().into(),
    };
    let first = OccurredAt::from_unix_millis(12);
    let replay = OccurredAt::from_unix_millis(100);
    {
        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        assert!(store.get(id).unwrap().is_none());
        store.put(id, &document, first).unwrap();
        assert!(matches!(
            SqliteDocumentStore::open(dir.path()),
            Err(LedgerError::InUse)
        ));
    }
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    store.put(id, &document, replay).unwrap();
    for different in [
        Document {
            name: None,
            ..document.clone()
        },
        Document {
            kind: DocumentType::Webp,
            ..document.clone()
        },
        Document {
            bytes: b"other".as_slice().into(),
            ..document.clone()
        },
    ] {
        assert!(matches!(
            store.put(id, &different, replay),
            Err(DocumentStoreError::Conflict)
        ));
    }
    drop(store);
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let stored = store.get(id).unwrap().unwrap();
    assert!(stored.document == document);
    assert_eq!(stored.stored_at, first);
    assert!(store.get(document_id(1)).unwrap().is_none());
    assert_eq!(
        fs::metadata(dir.path().join(FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn expiry_keeps_first_metadata_and_replay_does_not_restore_bytes() {
    let dir = private_dir();
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let old = document_id(0);
    let young = document_id(1);
    let empty = document_id(2);
    let cutoff = OccurredAt::from_unix_millis(12);
    let later = OccurredAt::from_unix_millis(13);
    let document = Document {
        kind: DocumentType::Pdf,
        name: Some("private.pdf".into()),
        bytes: b"%PDF-1.7\0\xff".as_slice().into(),
    };
    store.put(old, &document, cutoff).unwrap();
    store.put(old, &document, later).unwrap();
    store.put(young, &document, later).unwrap();
    store
        .put(
            empty,
            &Document {
                bytes: (&[][..]).into(),
                ..document.clone()
            },
            later,
        )
        .unwrap();
    assert_eq!(store.purge_through(cutoff).unwrap(), 1);
    let expired = DocumentExpired {
        document: old,
        stored_at: cutoff,
    };
    assert!(matches!(store.get(old), Err(DocumentReadError::Expired(e)) if e == expired));
    assert!(expired.to_string().contains("supplied again"));
    let stored = store.get(young).unwrap().unwrap();
    assert!(stored.document == document);
    assert_eq!(stored.stored_at, later);
    assert!(store.get(empty).unwrap().unwrap().document.bytes.is_empty());
    assert!(store.get(document_id(3)).unwrap().is_none());

    store.put(old, &document, later).unwrap();
    for different in [
        Document {
            name: None,
            ..document.clone()
        },
        Document {
            kind: DocumentType::Png,
            ..document.clone()
        },
    ] {
        assert!(matches!(
            store.put(old, &different, later),
            Err(DocumentStoreError::Conflict)
        ));
    }
    assert_eq!(store.purge_through(cutoff).unwrap(), 0);
    drop(store);
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    assert!(matches!(store.get(old), Err(DocumentReadError::Expired(e)) if e == expired));
}

#[test]
fn purge_scrubs_database_and_journal_and_reclaims_all_pages_while_open() {
    let dir = private_dir();
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let path = dir.path().join(FILE);
    let journal = dir.path().join(format!("{FILE}-journal"));
    let sentinel = b"sentinel for expired document bytes";
    let at = OccurredAt::from_unix_millis(0);
    // Creating the schema leaves free pages; the first cleanup reclaims them.
    assert_eq!(store.purge_through(at).unwrap(), 0);
    let baseline = fs::metadata(&path).unwrap().len();
    store
        .put(
            document_id(0),
            &Document {
                kind: DocumentType::Pdf,
                name: None,
                bytes: sentinel.repeat(8192).into(),
            },
            at,
        )
        .unwrap();
    assert!(fs::metadata(&path).unwrap().len() > baseline + 128 * 1024);
    assert_eq!(store.purge_through(at).unwrap(), 1);
    let journal = match fs::read(journal) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("read journal: {error}"),
    };
    assert!(
        !journal
            .windows(sentinel.len())
            .any(|window| window == sentinel),
        "expired bytes remain in journal"
    );
    let database = fs::read(&path).unwrap();
    assert!(
        !database
            .windows(sentinel.len())
            .any(|window| window == sentinel),
        "expired bytes remain in database"
    );
    assert_eq!(
        database.len() as u64,
        baseline,
        "not all freed pages were reclaimed"
    );
    assert_eq!(store.purge_through(at).unwrap(), 0);
    assert!(
        fs::read(&path).unwrap() == database,
        "a repeated cleanup changed the database"
    );
}

#[test]
fn cleanup_reclaims_existing_free_pages_even_if_nothing_more_expires() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let at = OccurredAt::from_unix_millis(12);
    assert_eq!(store.purge_through(at).unwrap(), 0);
    let baseline = fs::metadata(&path).unwrap().len();
    store
        .put(
            document_id(0),
            &Document {
                kind: DocumentType::Pdf,
                name: None,
                bytes: vec![0xA5; 64 * 1024].into(),
            },
            at,
        )
        .unwrap();
    drop(store);
    // Create free pages before running cleanup, which should reclaim them even without new expiry.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA secure_delete = ON; UPDATE documents SET bytes = NULL")
        .unwrap();
    drop(db);
    assert!(fs::metadata(&path).unwrap().len() > baseline);

    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    assert_eq!(store.purge_through(at).unwrap(), 0);
    assert_eq!(fs::metadata(path).unwrap().len(), baseline);
}

#[test]
fn a_failed_vacuum_leaves_due_bytes_readable_and_retry_reports_the_purge() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let at = OccurredAt::from_unix_millis(12);
    let old = document_id(0);
    let freed = document_id(1);
    let sentinel = b"private bytes from the due Document";
    let document = Document {
        kind: DocumentType::Pdf,
        name: None,
        bytes: sentinel.repeat(1024).into(),
    };
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    store.put(old, &document, at).unwrap();
    store
        .put(
            freed,
            &Document {
                bytes: vec![0xA5; 32 * 1024].into(),
                ..document.clone()
            },
            at,
        )
        .unwrap();
    drop(store);

    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute(
        "UPDATE documents SET bytes = NULL WHERE id = ?1",
        [freed.to_bytes()],
    )
    .unwrap();
    let size = u64::from(db.pragma_query_one::<u32>(None, "page_size").unwrap());
    let pages = u64::from(db.pragma_query_one::<u32>(None, "page_count").unwrap());
    drop(db);
    // Damage an already-free page's pointer-map entry, not the due Document's overflow chain.
    let offset = size + 5 * (pages - 3);
    assert!(offset + 5 <= 2 * size);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let mut entry = [0; 5];
    file.read_exact_at(&mut entry, offset).unwrap();
    assert_eq!(entry[0], 2, "expected a free page");
    file.write_all_at(&[0; 5], offset).unwrap();

    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let error = store.purge_through(at).unwrap_err();
    assert!(
        matches!(
            error,
            LedgerError::Storage {
                during: "reclaim expired Document space",
                cause: StorageCause::Damaged,
            }
        ),
        "{error:?}"
    );
    assert!(store.get(old).unwrap().unwrap().document == document);
    drop(store);

    file.write_all_at(&entry, offset).unwrap();
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    assert_eq!(store.purge_through(at).unwrap(), 1);
    assert!(matches!(store.get(old), Err(DocumentReadError::Expired(_))));
    assert_scrubbed(dir.path(), sentinel);
}

#[test]
fn a_refused_commit_keeps_due_bytes_and_retry_reports_the_purge() {
    let dir = private_dir();
    let at = OccurredAt::from_unix_millis(42);
    let id = document_id(0);
    let document = Document {
        kind: DocumentType::Pdf,
        name: None,
        bytes: b"due Document bytes".repeat(1024).into(),
    };
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    store.put(id, &document, at).unwrap();
    drop(store);

    rusqlite::Connection::open(dir.path().join(FILE))
        .unwrap()
        .execute_batch(
            "CREATE TABLE permit(id INTEGER PRIMARY KEY);
             CREATE TABLE audit(permit INTEGER REFERENCES permit(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER reject_commit AFTER UPDATE OF bytes ON documents
             WHEN (SELECT count(*) FROM documents) = 1
             BEGIN INSERT INTO audit VALUES (1); END;",
        )
        .unwrap();

    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let error = store.purge_through(at).unwrap_err();
    assert!(
        matches!(
            error,
            LedgerError::Storage {
                during: "expire Document bytes",
                cause: StorageCause::Constraint,
            }
        ),
        "{error:?}"
    );
    assert!(store.get(id).unwrap().unwrap().document == document);
    let young = document_id(1);
    store
        .put(young, &document, OccurredAt::from_unix_millis(43))
        .unwrap();
    assert_eq!(store.purge_through(at).unwrap(), 1);
    assert!(matches!(store.get(id), Err(DocumentReadError::Expired(_))));
    assert!(store.get(young).unwrap().unwrap().document == document);
}

#[test]
fn an_out_of_range_cutoff_keeps_due_bytes_and_retry_reports_the_purge() {
    let dir = private_dir();
    let at = OccurredAt::from_unix_millis(42);
    let id = document_id(0);
    let document = Document {
        kind: DocumentType::Pdf,
        name: None,
        bytes: b"due Document bytes".as_slice().into(),
    };
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    store.put(id, &document, at).unwrap();
    assert!(matches!(
        store.purge_through(OccurredAt::from_unix_millis(u64::MAX)),
        Err(LedgerError::Corrupt("occurrence time"))
    ));
    assert!(store.get(id).unwrap().unwrap().document == document);
    assert_eq!(store.purge_through(at).unwrap(), 1);
    assert!(matches!(store.get(id), Err(DocumentReadError::Expired(_))));
}

fn assert_scrubbed(dir: &std::path::Path, sentinel: &[u8]) {
    for name in [FILE, &format!("{FILE}-journal")] {
        match fs::read(dir.join(name)) {
            Ok(bytes) => assert!(
                !bytes
                    .windows(sentinel.len())
                    .any(|window| window == sentinel),
                "expired bytes remain in {name}"
            ),
            Err(error) if name != FILE && error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("read {name}: {error}"),
        }
    }
}

fn open_v1(dir: &std::path::Path) -> rusqlite::Connection {
    let path = dir.join(FILE);
    let db = rusqlite::Connection::open(&path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    db.execute_batch(
        "PRAGMA auto_vacuum = NONE;
         PRAGMA secure_delete = OFF;
         PRAGMA page_size = 4096;
         CREATE TABLE documents (
             id BLOB PRIMARY KEY CHECK (length(id) = 16),
             mime TEXT NOT NULL CHECK (mime IN ('application/pdf', 'image/jpeg', 'image/png',
                 'image/gif', 'image/webp', 'image/heic', 'image/heif', 'image/tiff', 'image/bmp')),
             name TEXT,
             bytes BLOB NOT NULL,
             stored_at INTEGER NOT NULL CHECK (stored_at >= 0)
         ) STRICT;
         PRAGMA user_version = 1;",
    )
    .unwrap();
    db
}

#[test]
fn v1_documents_survive_the_upgrade_and_expiry_scrubs_stale_cells() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let db = open_v1(dir.path());
    let sentinel = b"legacy document bytes";
    let rows = (0..256)
        .map(|part| {
            let id = document_id(part);
            let name = format!("legacy-{part}.pdf");
            let at = OccurredAt::from_unix_millis(u64::from(part));
            let mut bytes = vec![0xA5; 512 + (part as usize * 97 % 1280)];
            bytes[..sentinel.len()].copy_from_slice(sentinel);
            (id, name, bytes, at)
        })
        .collect::<Vec<_>>();
    for (id, name, bytes, at) in &rows {
        db.execute(
            "INSERT INTO documents VALUES (?1, 'application/pdf', ?2, ?3, ?4)",
            (id.to_bytes(), name, bytes, at.unix_millis() as i64),
        )
        .unwrap();
    }
    drop(db);
    let legacy = fs::read(&path).unwrap();
    assert!(
        legacy
            .windows(sentinel.len())
            .filter(|w| *w == sentinel)
            .count()
            > rows.len(),
        "fixture did not leave stale cells"
    );
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    for (id, name, bytes, at) in &rows {
        let stored = store.get(*id).unwrap().unwrap();
        assert_eq!(stored.document.kind, DocumentType::Pdf);
        assert_eq!(stored.document.name.as_deref(), Some(name.as_str()));
        assert_eq!(stored.document.bytes.as_ref(), bytes);
        assert_eq!(stored.stored_at, *at);
    }
    let before = fs::metadata(&path).unwrap().len();
    assert_eq!(
        store
            .purge_through(OccurredAt::from_unix_millis(255))
            .unwrap(),
        rows.len()
    );
    assert_eq!(fs::metadata(&path).unwrap().len(), before);
    assert_scrubbed(dir.path(), sentinel);
}

#[test]
fn a_constraint_violation_refuses_the_v1_upgrade_without_changing_the_file() {
    let dir = private_dir();
    let db = open_v1(dir.path());
    db.execute(
        "INSERT INTO documents VALUES (?1, 'application/pdf', 'healthy', X'01', 42)",
        [document_id(0).to_bytes()],
    )
    .unwrap();
    db.execute_batch("PRAGMA ignore_check_constraints = ON;")
        .unwrap();
    db.execute(
        "INSERT INTO documents VALUES (?1, 'private MIME', 'private name', X'02', 42)",
        [document_id(1).to_bytes()],
    )
    .unwrap();
    drop(db);
    assert_v1_upgrade_refused(dir.path());
}

#[test]
fn corrupt_values_refuse_the_v1_upgrade_without_changing_the_file() {
    let cases = [
        (
            "bytes BLOB NOT NULL",
            "bytes BLOB",
            "'application/pdf', 'corrupt', NULL, 42",
            "NULL value in documents.bytes",
        ),
        (
            "stored_at INTEGER",
            "stored_at ANY",
            "'application/pdf', 'corrupt', X'02', '123'",
            "non-INTEGER value in documents.stored_at",
        ),
        (
            "stored_at INTEGER",
            "stored_at ANY",
            "'application/pdf', 'corrupt', X'02', 123.0",
            "non-INTEGER value in documents.stored_at",
        ),
        (
            "name TEXT",
            "name ANY",
            "'application/pdf', 45, X'02', 42",
            "non-TEXT value in documents.name",
        ),
    ];
    for (column, relaxed, values, expected) in cases {
        let dir = private_dir();
        let db = open_v1(dir.path());
        db.execute(
            "INSERT INTO documents VALUES (?1, 'application/pdf', 'healthy', X'01', 42)",
            [document_id(0).to_bytes()],
        )
        .unwrap();
        insert_corrupt_row(
            &db,
            column,
            relaxed,
            &document_id(1).to_bytes(),
            values,
            &[expected],
        );
        assert_eq!(db.pragma_query_one::<i64>(None, "user_version").unwrap(), 1);
        drop(db);
        assert_v1_upgrade_refused(dir.path());
    }
}

fn insert_corrupt_row(
    db: &rusqlite::Connection,
    column: &str,
    relaxed: &str,
    id: &dyn rusqlite::ToSql,
    values: &str,
    expected: &[&str],
) {
    let schema_sql = "SELECT sql FROM sqlite_schema WHERE name = 'documents'";
    let original: String = db.query_row(schema_sql, [], |row| row.get(0)).unwrap();
    assert!(original.contains(column), "{original}");
    db.execute_batch("PRAGMA writable_schema = ON").unwrap();
    db.execute(
        "UPDATE sqlite_schema SET sql = replace(sql, ?1, ?2) WHERE name = 'documents'",
        (column, relaxed),
    )
    .unwrap();
    db.execute_batch("PRAGMA writable_schema = RESET").unwrap();
    let ignore_check = column == "mime TEXT" || column == "id BLOB";
    if ignore_check {
        db.execute_batch("PRAGMA ignore_check_constraints = ON")
            .unwrap();
    }
    db.execute(&format!("INSERT INTO documents VALUES (?1, {values})"), [id])
        .unwrap();
    if ignore_check {
        db.execute_batch("PRAGMA ignore_check_constraints = OFF")
            .unwrap();
    }
    db.execute_batch("PRAGMA writable_schema = ON").unwrap();
    db.execute(
        "UPDATE sqlite_schema SET sql = ?1 WHERE name = 'documents'",
        [&original],
    )
    .unwrap();
    db.execute_batch("PRAGMA writable_schema = RESET").unwrap();
    assert_eq!(
        db.query_row(schema_sql, [], |row| row.get::<_, String>(0))
            .unwrap(),
        original
    );
    let mut problems = Vec::new();
    db.pragma_query(None, "integrity_check", |row| {
        problems.push(row.get::<_, String>(0)?);
        Ok(())
    })
    .unwrap();
    assert_eq!(problems, expected, "{values}");
}

#[test]
fn purge_skips_corrupt_rows_without_changing_them() {
    for (column, relaxed, values, expected, field) in [
        (
            "stored_at INTEGER",
            "stored_at ANY",
            "'application/pdf', 'corrupt', X'02', 123.0",
            "non-INTEGER value in documents.stored_at",
            "Document storage time",
        ),
        (
            "stored_at INTEGER",
            "stored_at ANY",
            "'application/pdf', 'corrupt', X'02', '123'",
            "non-INTEGER value in documents.stored_at",
            "Document storage time",
        ),
        (
            "name TEXT",
            "name ANY",
            "'application/pdf', 45, X'02', 42",
            "non-TEXT value in documents.name",
            "Document name",
        ),
        (
            "bytes BLOB",
            "bytes ANY",
            "'application/pdf', 'corrupt', 'text', 42",
            "non-BLOB value in documents.bytes",
            "Document bytes",
        ),
    ] {
        assert_purge_skips_corrupt_row(column, relaxed, values, &[expected], Some(field));
    }
}

#[test]
fn purge_skips_corrupt_rows_with_blob_mime() {
    assert_purge_skips_corrupt_mime("X'626164'");
}

#[test]
fn purge_skips_corrupt_rows_with_integer_mime() {
    assert_purge_skips_corrupt_mime("45");
}

fn assert_purge_skips_corrupt_mime(mime: &str) {
    assert_purge_skips_corrupt_row(
        "mime TEXT",
        "mime ANY",
        &format!("{mime}, 'corrupt', X'02', 42"),
        &[
            "non-TEXT value in documents.mime",
            "CHECK constraint failed in documents",
        ],
        Some("Document type"),
    );
}

#[test]
fn purge_skips_corrupt_rows_with_text_id() {
    assert_purge_skips_corrupt_row(
        "id BLOB",
        "id ANY",
        "'application/pdf', 'corrupt', X'02', 42",
        &[
            "non-BLOB value in documents.id",
            "CHECK constraint failed in documents",
        ],
        None,
    );
}

fn assert_purge_skips_corrupt_row(
    column: &str,
    relaxed: &str,
    values: &str,
    expected: &[&str],
    field: Option<&str>,
) {
    use rusqlite::{ToSql, types::Value};

    let dir = private_dir();
    let path = dir.path().join(FILE);
    let at = OccurredAt::from_unix_millis(42);
    let cutoff = OccurredAt::from_unix_millis(123);
    let valid = document_id(0);
    // UTF-8 text whose 16 bytes also form a valid UUIDv5 for the public lookup.
    let text_id = "abcdefPéjklmnop";
    let corrupt = if field.is_some() {
        document_id(1)
    } else {
        DocumentId::from_bytes(text_id.as_bytes().try_into().unwrap()).unwrap()
    };
    let blob_id = corrupt.to_bytes();
    let key: &dyn ToSql = if field.is_some() { &blob_id } else { &text_id };
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    store
        .put(
            valid,
            &Document {
                kind: DocumentType::Pdf,
                name: None,
                bytes: b"\x01".as_slice().into(),
            },
            at,
        )
        .unwrap();
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(db.pragma_query_one::<i64>(None, "user_version").unwrap(), 2);
    insert_corrupt_row(&db, column, relaxed, key, values, expected);
    let snapshot = |db: &rusqlite::Connection| {
        db.query_row(
            "SELECT id, mime, name, bytes, stored_at,
                    typeof(id), typeof(mime), typeof(name), typeof(bytes), typeof(stored_at)
             FROM documents WHERE id = ?1",
            [key],
            |row| {
                (0..10)
                    .map(|i| row.get::<_, Value>(i))
                    .collect::<Result<Vec<_>, _>>()
            },
        )
        .unwrap()
    };
    let before = snapshot(&db);
    drop(db);

    let document = Document {
        kind: DocumentType::Pdf,
        name: Some(
            if field == Some("Document name") {
                "45"
            } else {
                "corrupt"
            }
            .into(),
        ),
        bytes: if field == Some("Document bytes") {
            b"text".as_slice()
        } else {
            b"\x02".as_slice()
        }
        .into(),
    };
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let assert_corrupt = |phase| {
        let Some(field) = field else {
            assert!(
                store.get(corrupt).unwrap().is_none(),
                "{values}: TEXT ID became reachable {phase}"
            );
            return;
        };
        assert!(
            matches!(store.get(corrupt), Err(DocumentReadError::Storage(LedgerError::Corrupt(actual))) if actual == field),
            "{values}: read did not report corrupt {field} {phase}"
        );
        assert!(
            matches!(store.put(corrupt, &document, at), Err(DocumentStoreError::Storage(LedgerError::Corrupt(actual))) if actual == field),
            "{values}: replay did not report corrupt {field} {phase}"
        );
    };
    assert_corrupt("before purge");
    let purged = store.purge_through(cutoff).unwrap();
    assert_corrupt("after purge");
    assert_eq!(purged, 1, "{values}");
    assert!(matches!(
        store.get(valid),
        Err(DocumentReadError::Expired(_))
    ));
    assert_eq!(store.purge_through(cutoff).unwrap(), 0);
    drop(store);
    let db = rusqlite::Connection::open(path).unwrap();
    assert_eq!(snapshot(&db), before, "{values}");
}

fn assert_v1_upgrade_refused(dir: &std::path::Path) {
    let path = dir.join(FILE);
    let before = fs::read(&path).unwrap();
    let error = SqliteDocumentStore::open(dir)
        .err()
        .expect("invalid v1 row was accepted");
    assert_eq!(
        error.to_string(),
        "cannot upgrade the schema: refused by a schema rule"
    );
    assert!(
        fs::read(path).unwrap() == before,
        "failed upgrade changed the v1 file"
    );
}

#[test]
fn a_nonprivate_directory_and_symlink_are_refused_without_touching_the_target() {
    let dir = private_dir();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750)).unwrap();
    assert!(SqliteDocumentStore::open(dir.path()).is_err());
    assert!(!dir.path().join(FILE).exists());
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let other = tempfile::tempdir().unwrap();
    let file = other.path().join("unrelated");
    fs::write(&file, b"kept").unwrap();
    symlink(&file, dir.path().join(FILE)).unwrap();
    assert!(SqliteDocumentStore::open(dir.path()).is_err());
    assert_eq!(fs::read(file).unwrap(), b"kept");
    fs::remove_file(dir.path().join(FILE)).unwrap();
    let alias = other.path().join("alias");
    symlink(dir.path(), &alias).unwrap();
    assert!(SqliteDocumentStore::open(&alias).is_err());
}

#[test]
fn fifo_database_is_refused_promptly_without_a_reader() {
    assert_fifo_refused(false);
}

#[test]
fn fifo_database_is_refused_promptly_with_a_reader() {
    assert_fifo_refused(true);
}

fn assert_fifo_refused(with_reader: bool) {
    let dir = private_dir();
    let fifo = dir.path().join(FILE);
    let path = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: path is a NUL-terminated string valid for the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let _reader = with_reader.then(|| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap()
    });
    let (done, result) = channel();
    let state = dir.path().to_owned();
    thread::spawn(move || {
        let error = SqliteDocumentStore::open(&state).err();
        let _ = done.send(error);
    });
    let error = result
        .recv_timeout(Duration::from_secs(2))
        .expect("FIFO open blocked");
    assert!(
        matches!(
            error,
            Some(LedgerError::Storage {
                during: "use the state file (it must be a regular file that you own and can write)",
                cause: StorageCause::CannotOpen,
            })
        ),
        "{error:?}"
    );
}

#[test]
fn malformed_names_and_negative_times_are_corrupt_and_not_overwritten() {
    let id = document_id(0);
    let document = Document {
        kind: DocumentType::Pdf,
        name: Some("private name".into()),
        bytes: b"private content".as_slice().into(),
    };
    let time = OccurredAt::from_unix_millis(1);
    for (corruption, field) in [
        ("name = CAST(X'FF' AS TEXT)", "Document name"),
        ("stored_at = -1", "Document storage time"),
    ] {
        let dir = private_dir();
        let path = dir.path().join(FILE);
        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        store.put(id, &document, time).unwrap();
        drop(store);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(&format!(
                "PRAGMA ignore_check_constraints = ON; UPDATE documents SET {corruption}"
            ))
            .unwrap();

        let before = fs::read(&path).unwrap();
        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        let error = store.get(id).err().unwrap();
        assert!(
            matches!(error, DocumentReadError::Storage(LedgerError::Corrupt(actual)) if actual == field)
        );
        let message = format!("stored {field} is invalid");
        assert_eq!(error.to_string(), message);
        let error = store.put(id, &document, time).unwrap_err();
        assert!(
            matches!(error, DocumentStoreError::Storage(LedgerError::Corrupt(actual)) if actual == field)
        );
        assert_eq!(error.to_string(), message);
        drop(store);
        assert!(
            fs::read(&path).unwrap() == before,
            "replay changed corrupt Document"
        );

        if field == "Document storage time" {
            let due = document_id(1);
            let store = SqliteDocumentStore::open(dir.path()).unwrap();
            store.put(due, &document, time).unwrap();
            assert_eq!(store.purge_through(time).unwrap(), 1);
            assert!(matches!(store.get(due), Err(DocumentReadError::Expired(_))));
            drop(store);
            let db = rusqlite::Connection::open(path).unwrap();
            let bytes: Vec<u8> = db
                .query_row(
                    "SELECT bytes FROM documents WHERE id = ?1",
                    [id.to_bytes()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(bytes, document.bytes.as_ref());
        }
    }
}

#[test]
fn a_non_database_is_refused_when_configuring_the_state_file() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    fs::write(&path, [b'x'; 512]).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();

    let error = SqliteDocumentStore::open(dir.path()).err().unwrap();
    assert_eq!(
        error.to_string(),
        "cannot configure the state file: damaged"
    );
}

#[test]
fn a_refused_auto_vacuum_pragma_is_reported_without_sqlite_text_or_path() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    // An empty file only needs a rollback journal once auto-vacuum is set.
    block_rollback_journal(dir.path());

    let error = SqliteDocumentStore::open(dir.path()).err().unwrap();
    assert_eq!(
        error.to_string(),
        "cannot configure the state file: cannot open"
    );
}

fn block_rollback_journal(dir: &std::path::Path) {
    symlink(
        dir.join("missing/journal"),
        dir.join(format!("{FILE}-journal")),
    )
    .unwrap();
}

#[test]
fn a_refused_wal_transition_is_reported_without_sqlite_text_or_path() {
    let dir = private_dir();
    drop(SqliteDocumentStore::open(dir.path()).unwrap());
    let path = dir.path().join(FILE);
    let db = rusqlite::Connection::open(path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA journal_mode = WAL", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    drop(db);
    // Opening the v2 schema in WAL needs no rollback journal, but leaving WAL does.
    block_rollback_journal(dir.path());

    let error = SqliteDocumentStore::open(dir.path()).err().unwrap();
    assert_eq!(
        error.to_string(),
        "cannot configure the Document store: cannot open"
    );
}

#[test]
fn a_corrupt_row_and_unknown_schema_are_refused_with_safe_errors() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let id = document_id(0);
    let document = Document {
        kind: DocumentType::Pdf,
        name: None,
        bytes: b"secret".as_slice().into(),
    };
    let time = OccurredAt::from_unix_millis(1);
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    store.put(id, &document, time).unwrap();
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA ignore_check_constraints = ON; UPDATE documents SET mime = 'private value';",
    )
    .unwrap();
    drop(db);
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    assert_eq!(
        store.get(id).err().unwrap().to_string(),
        "stored Document type is invalid"
    );
    assert!(matches!(
        store.put(id, &document, time),
        Err(DocumentStoreError::Storage(LedgerError::Corrupt(_)))
    ));
    drop(store);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA user_version = 99")
        .unwrap();
    assert!(matches!(
        SqliteDocumentStore::open(dir.path()),
        Err(LedgerError::UnsupportedSchema {
            found: 99,
            expected: 2
        })
    ));
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        99
    );
}
