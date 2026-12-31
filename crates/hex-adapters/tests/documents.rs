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
        IntakeId::derive(b"\r\nDocument store fixture"),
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
    let database = assert_scrubbed(dir.path(), sentinel);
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
fn rolling_expiry_scrubs_stale_cells_on_live_pages() {
    const PREFIX: &[u8] = b"HEX-DOC:";
    let mut leaks = Vec::new();
    for seed in [6_u32, 27, 81] {
        let dir = private_dir();
        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        let mut state = seed;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut inserted = Vec::new();
        let mut first_leak = None;
        for day in 0..6 {
            for _ in 0..12 {
                let part = inserted.len() as u32;
                let at = day + u64::from(next() % 4);
                let size = if next().is_multiple_of(8) {
                    20_000 + next() % 40_000
                } else {
                    200 + next() % 1600
                };
                let marker = [PREFIX, &part.to_be_bytes()].concat();
                let document = Document {
                    kind: DocumentType::Pdf,
                    name: None,
                    bytes: marker.repeat((size as usize).div_ceil(marker.len())).into(),
                };
                store
                    .put(
                        document_id(part),
                        &document,
                        OccurredAt::from_unix_millis(at),
                    )
                    .unwrap();
                inserted.push((at, document));
            }

            assert_eq!(
                store
                    .purge_through(OccurredAt::from_unix_millis(day))
                    .unwrap(),
                inserted.iter().filter(|(at, _)| *at == day).count(),
                "seed {seed}, day {day}"
            );
            for (part, (at, document)) in
                inserted.iter().enumerate().filter(|(_, (at, _))| *at > day)
            {
                let stored = store.get(document_id(part as u32)).unwrap().unwrap();
                assert!(
                    stored.document == *document,
                    "seed {seed}, day {day}, Document {part}"
                );
                assert_eq!(stored.stored_at, OccurredAt::from_unix_millis(*at));
            }
            for file in [FILE, &format!("{FILE}-journal")] {
                let bytes = match fs::read(dir.path().join(file)) {
                    Ok(bytes) => bytes,
                    Err(error) if file != FILE && error.kind() == std::io::ErrorKind::NotFound => {
                        continue;
                    }
                    Err(error) => panic!("read {file}: {error}"),
                };
                if let Some(part) = bytes.windows(PREFIX.len() + 4).find_map(|window| {
                    let suffix = window.strip_prefix(PREFIX)?;
                    let part = u32::from_be_bytes(suffix.try_into().unwrap()) as usize;
                    inserted.get(part).filter(|(at, _)| *at <= day)?;
                    Some(part)
                }) {
                    first_leak.get_or_insert((seed, day, file.to_owned(), part));
                }
            }
        }
        leaks.extend(first_leak);
    }
    assert!(
        leaks.is_empty(),
        "expired sentinel remains (seed, day, file, Document): {leaks:?}"
    );
}

#[test]
fn repeated_purges_pack_small_documents_and_keep_metadata() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let mut expired = Vec::new();
    let mut young = Vec::new();
    for batch in 0..3 {
        let marker = format!("%PDF-1.7 private batch {batch}\n");
        let cutoff = OccurredAt::from_unix_millis(u64::from((batch + 1) * 60));
        for part in batch * 60..(batch + 1) * 60 {
            let id = document_id(part);
            let name = format!("document-{part}.pdf");
            let at = OccurredAt::from_unix_millis(u64::from(part + 1));
            let mut bytes = format!("{marker}Document {part}\n").into_bytes();
            bytes.resize(3_000, 0xA5);
            store
                .put(
                    id,
                    &Document {
                        kind: DocumentType::Pdf,
                        name: Some(name.as_str().into()),
                        bytes: bytes.into(),
                    },
                    at,
                )
                .unwrap();
            expired.push((id, name, at));
        }
        let id = document_id(180 + batch);
        let at = OccurredAt::from_unix_millis(181 + u64::from(batch));
        let document = Document {
            kind: DocumentType::Pdf,
            name: Some(format!("young-{batch}.pdf").into()),
            bytes: vec![0xB0 + batch as u8; 3_000].into(),
        };
        store.put(id, &document, at).unwrap();
        young.push((id, document, at));

        let before = fs::metadata(&path).unwrap().len();
        assert_eq!(store.purge_through(cutoff).unwrap(), 60);
        let after = assert_scrubbed(dir.path(), marker.as_bytes()).len() as u64;
        eprintln!("batch {}: {before} -> {after} bytes", batch + 1);
        assert!(after <= before / 4, "small Documents left live pages");
        assert_eq!(store.purge_through(cutoff).unwrap(), 0);
    }
    for (id, _, at) in &expired {
        assert!(matches!(
            store.get(*id),
            Err(DocumentReadError::Expired(e)) if e.document == *id && e.stored_at == *at
        ));
    }
    for (id, document, at) in young {
        let stored = store.get(id).unwrap().unwrap();
        assert!(stored.document == document);
        assert_eq!(stored.stored_at, at);
    }
    drop(store);

    let db = rusqlite::Connection::open(&path).unwrap();
    let mut row = db
        .prepare("SELECT id, mime, name, bytes, stored_at FROM documents WHERE id = ?1")
        .unwrap();
    for (id, name, at) in expired {
        let metadata = row
            .query_row([id.to_bytes()], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<Vec<u8>>>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .unwrap();
        assert_eq!(
            metadata,
            (
                id.to_bytes().to_vec(),
                "application/pdf".into(),
                name,
                None,
                at.unix_millis() as i64,
            )
        );
    }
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
             CREATE TRIGGER reject_commit AFTER INSERT ON documents
             WHEN NEW.bytes IS NULL AND (SELECT count(*) FROM documents) = 1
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
fn a_refused_reinsert_restores_all_due_bytes_and_can_retry_on_the_same_store() {
    let dir = private_dir();
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let cutoff = OccurredAt::from_unix_millis(3);
    let rows = (0..4)
        .map(|part| {
            let id = document_id(part);
            let document = Document {
                kind: DocumentType::Pdf,
                name: Some(format!("document-{part}.pdf").into()),
                bytes: vec![0xA0 + part as u8; 3_000].into(),
            };
            let at = OccurredAt::from_unix_millis(u64::from(part + 1));
            store.put(id, &document, at).unwrap();
            (id, document, at)
        })
        .collect::<Vec<_>>();
    drop(store);

    rusqlite::Connection::open(dir.path().join(FILE))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_reinsert BEFORE INSERT ON documents
             WHEN NEW.bytes IS NULL
               AND EXISTS (SELECT 1 FROM documents WHERE bytes IS NULL)
               AND NOT EXISTS (SELECT 1 FROM documents WHERE stored_at = 5)
             BEGIN SELECT RAISE(ABORT, 'refused tombstone'); END;",
        )
        .unwrap();

    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let error = store.purge_through(cutoff).unwrap_err();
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
    for (id, document, at) in &rows {
        let stored = store.get(*id).unwrap().unwrap();
        assert!(stored.document == *document);
        assert_eq!(stored.stored_at, *at);
    }

    store
        .put(document_id(4), &rows[3].1, OccurredAt::from_unix_millis(5))
        .unwrap();
    assert_eq!(store.purge_through(cutoff).unwrap(), 3);
    for (id, _, at) in &rows[..3] {
        assert!(matches!(
            store.get(*id),
            Err(DocumentReadError::Expired(e)) if e.document == *id && e.stored_at == *at
        ));
    }
}

#[test]
fn purge_preserves_due_metadata_that_cannot_be_inserted_or_decoded_normally() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let healthy = document_id(0);
    let cutoff = OccurredAt::from_unix_millis(42);
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    store
        .put(
            healthy,
            &Document {
                kind: DocumentType::Pdf,
                name: None,
                bytes: b"healthy".as_slice().into(),
            },
            cutoff,
        )
        .unwrap();
    drop(store);

    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA ignore_check_constraints = ON;
         INSERT INTO documents VALUES
            (X'01010101010101010101010101010101', 'bogus/x', 'wrong MIME', X'01', 40),
            (X'0202', 'application/pdf', 'short ID', X'02', 41),
            (X'03030303030303030303030303030303', 'application/pdf', CAST(X'6100ff62' AS TEXT), X'03', 42);",
    )
    .unwrap();
    let snapshot = |db: &rusqlite::Connection| {
        db.prepare(
            "SELECT id, mime, CAST(name AS BLOB), stored_at,
                    typeof(id), typeof(mime), typeof(name), typeof(stored_at)
             FROM documents ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            (0..8)
                .map(|i| row.get::<_, rusqlite::types::Value>(i))
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    let before = snapshot(&db);
    drop(db);

    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    assert_eq!(store.purge_through(cutoff).unwrap(), 4);
    assert!(matches!(
        store.get(healthy),
        Err(DocumentReadError::Expired(e)) if e.document == healthy && e.stored_at == cutoff
    ));
    drop(store);
    let db = rusqlite::Connection::open(path).unwrap();
    assert_eq!(snapshot(&db), before);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE bytes IS NULL",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        4
    );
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

fn assert_scrubbed(dir: &std::path::Path, sentinel: &[u8]) -> Vec<u8> {
    let check = |name: &str, bytes: &[u8]| {
        assert!(
            !bytes
                .windows(sentinel.len())
                .any(|window| window == sentinel),
            "expired bytes remain in {name}"
        );
    };
    let database = fs::read(dir.join(FILE)).unwrap_or_else(|error| panic!("read {FILE}: {error}"));
    check(FILE, &database);
    let journal = format!("{FILE}-journal");
    match fs::read(dir.join(&journal)) {
        Ok(bytes) => check(&journal, &bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("read {journal}: {error}"),
    }
    database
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
    db.execute(
        &format!("INSERT INTO documents VALUES (?1, {values})"),
        [id],
    )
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

#[test]
fn a_missing_index_entry_refuses_the_v1_upgrade_without_changing_the_file() {
    let dir = private_dir();
    let db = open_v1(dir.path());
    db.execute(
        "INSERT INTO documents VALUES (?1, 'application/pdf', 'private name', X'01', 42)",
        [document_id(0).to_bytes()],
    )
    .unwrap();
    // Leave the index empty, then make its schema require an entry for the row.
    db.execute_batch(
        "CREATE INDEX by_name ON documents(name) WHERE 0;
         PRAGMA writable_schema = ON;
         UPDATE sqlite_schema SET sql = 'CREATE INDEX by_name ON documents(name)'
         WHERE name = 'by_name';
         PRAGMA writable_schema = RESET;",
    )
    .unwrap();
    let problem: String = db
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(problem, "wrong # of entries in index by_name");
    drop(db);
    assert_v1_upgrade_refused(dir.path());
}

fn assert_v1_upgrade_refused(dir: &std::path::Path) {
    let path = dir.join(FILE);
    let before = fs::read(&path).unwrap();
    let error = SqliteDocumentStore::open(dir)
        .err()
        .expect("damaged v1 file was accepted");
    assert_eq!(error.to_string(), "cannot upgrade the schema: damaged");
    assert!(matches!(
        error,
        LedgerError::Storage {
            during: "upgrade the schema",
            cause: StorageCause::Damaged,
        }
    ));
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
fn a_refused_exclusive_lock_is_reported_without_sqlite_text_or_path() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    // Block the rollback journal so BEGIN EXCLUSIVE fails on the empty file.
    block_rollback_journal(dir.path());

    let error = SqliteDocumentStore::open(dir.path()).err().unwrap();
    assert_eq!(error.to_string(), "cannot lock the state file: cannot open");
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

fn assert_version_zero_document_store_is_refused(sql: &str, in_wal: bool) {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let db = rusqlite::Connection::open(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    if in_wal {
        db.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        db.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
    }
    db.execute_batch(sql).unwrap();
    drop(db);

    let wal = dir.path().join(format!("{FILE}-wal"));
    let wal_before = in_wal.then(|| fs::read(&wal).unwrap());
    let before = fs::read(&path).unwrap();
    let refused = SqliteDocumentStore::open(dir.path());
    assert!(
        matches!(
            refused,
            Err(LedgerError::UnsupportedSchema {
                found: 0,
                expected: 2
            })
        ),
        "unexpected refusal: {:?}",
        refused.err()
    );
    assert!(fs::read(path).unwrap() == before, "Document file changed");
    if let Some(wal_before) = wal_before {
        assert!(wal.exists(), "refusal removed the WAL");
        assert!(
            fs::read(wal).unwrap() == wal_before,
            "refusal changed the WAL"
        );
    }
}

const UNRELATED_TABLE: &str =
    "CREATE TABLE unrelated (id INTEGER); INSERT INTO unrelated VALUES (1);";

#[test]
fn a_version_zero_document_store_with_only_an_application_id_is_refused_unchanged() {
    assert_version_zero_document_store_is_refused("PRAGMA application_id = 1234;", false);
}

#[test]
fn a_version_zero_document_store_with_an_unrelated_table_is_refused_unchanged() {
    assert_version_zero_document_store_is_refused(UNRELATED_TABLE, false);
}

#[test]
fn a_version_zero_document_store_with_uncheckpointed_wal_is_refused_unchanged() {
    assert_version_zero_document_store_is_refused(UNRELATED_TABLE, true);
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
