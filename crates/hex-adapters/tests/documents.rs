use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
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
    let baseline = fs::metadata(&path).unwrap().len();
    let sentinel = b"sentinel for expired document bytes";
    let at = OccurredAt::from_unix_millis(0);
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
fn cleanup_reclaims_space_left_by_a_committed_purge_even_if_nothing_more_expires() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let baseline = fs::metadata(&path).unwrap().len();
    let at = OccurredAt::from_unix_millis(12);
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
    // Model an interruption after the purge commit but before the vacuum.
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
fn a_v1_document_survives_the_upgrade_and_can_expire_without_shrinking() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA auto_vacuum = NONE;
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
    let id = document_id(0);
    let sentinel = b"legacy document bytes";
    let bytes = sentinel.repeat(1024);
    db.execute(
        "INSERT INTO documents VALUES (?1, 'application/pdf', 'legacy.pdf', ?2, 42)",
        (id.to_bytes(), &bytes),
    )
    .unwrap();
    drop(db);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let stored = store.get(id).unwrap().unwrap();
    assert_eq!(stored.document.kind, DocumentType::Pdf);
    assert_eq!(stored.document.name.as_deref(), Some("legacy.pdf"));
    assert_eq!(stored.document.bytes, bytes);
    assert_eq!(stored.stored_at.unix_millis(), 42);
    let before = fs::metadata(&path).unwrap().len();
    assert_eq!(store.purge_through(stored.stored_at).unwrap(), 1);
    let database = fs::read(path).unwrap();
    assert_eq!(database.len() as u64, before);
    assert!(
        !database
            .windows(sentinel.len())
            .any(|window| window == sentinel)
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
    }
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
