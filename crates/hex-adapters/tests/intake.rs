//! Intake store contract: an outcome per delivery, committed atomically with its event,
//! readable after reopening, never replaced, and only in a private directory.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use hex_adapters::intake::{FILE, SqliteIntakeStore, StoredFailure, StoredIntake};
use hex_application::{IntakeStore, IntakeWork, LedgerError, Recorded};
use hex_domain::{
    AcceptanceFailed, Category, EventId, IntakeAccepted, IntakeFailure, IntakeId, IntakeState,
    MailDelivery, MailSource, OccurredAt, Refusal, RunId, Uid, UidValidity,
};
use tempfile::TempDir;

fn private_dir() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn delivery(validity: u32, uid: u32) -> MailDelivery {
    MailDelivery {
        validity: UidValidity::new(validity).unwrap(),
        uid: Uid::new(uid).unwrap(),
    }
}

fn accepted(delivery: MailDelivery) -> IntakeAccepted {
    IntakeAccepted {
        id: EventId::generate(),
        intake: IntakeId::generate(),
        run: RunId::generate(),
        delivery,
        category: Category::Er,
        at: OccurredAt::from_unix_millis(1),
    }
}

fn refused(delivery: MailDelivery) -> AcceptanceFailed {
    AcceptanceFailed {
        id: EventId::generate(),
        run: RunId::generate(),
        delivery,
        refusal: Refusal::TooLarge { size: 9, limit: 8 },
        at: OccurredAt::from_unix_millis(1),
    }
}

#[test]
fn each_delivery_keeps_its_first_outcome_across_reopening() {
    let dir = private_dir();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let other = MailSource::new("hex", "imap.example.org", 993);
    let raw = b"From: a\r\n\r\nbody \x00\xff".to_vec();
    let first = accepted(delivery(1, 1));
    let failure = refused(delivery(1, 2));
    {
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let want = Recorded::Accepted {
            intake: first.intake,
            run: first.run,
            category: Category::Er,
        };
        assert_eq!(store.accept(&source, &first, &raw).unwrap(), want);
        // Repeating the delivery, as after a crash before its move, keeps the first outcome.
        assert_eq!(
            store
                .accept(&source, &accepted(delivery(1, 1)), b"other")
                .unwrap(),
            want
        );
        assert_eq!(
            store.refuse(&source, &refused(delivery(1, 1))).unwrap(),
            want
        );

        let refusal = Recorded::Failed {
            run: failure.run,
            refusal: failure.refusal,
        };
        assert_eq!(store.refuse(&source, &failure).unwrap(), refusal);
        assert_eq!(
            store
                .accept(&source, &accepted(delivery(1, 2)), &raw)
                .unwrap(),
            refusal
        );

        // Another UIDVALIDITY or another account is another delivery.
        assert_ne!(
            store
                .accept(&source, &accepted(delivery(2, 1)), &raw)
                .unwrap(),
            want
        );
        assert_eq!(store.recorded(&other, delivery(1, 1)).unwrap(), None);
        assert!(
            store
                .accept(&other, &accepted(delivery(1, 1)), &raw)
                .is_ok()
        );

        // One process at a time.
        assert!(matches!(
            SqliteIntakeStore::open(dir.path()),
            Err(LedgerError::InUse)
        ));
    }

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    assert_eq!(
        store.recorded(&source, delivery(1, 1)).unwrap(),
        Some(Recorded::Accepted {
            intake: first.intake,
            run: first.run,
            category: Category::Er
        })
    );
    let intakes = store.intakes(&source).unwrap();
    assert_eq!(intakes.len(), 2);
    assert_eq!(
        intakes[0],
        StoredIntake {
            id: first.intake,
            run: first.run,
            delivery: delivery(1, 1),
            category: Category::Er,
            state: IntakeState::Pending,
            raw,
        }
    );
    assert_eq!(
        store.failures(&source).unwrap(),
        [StoredFailure {
            run: failure.run,
            delivery: delivery(1, 2),
            refusal: Refusal::TooLarge { size: 9, limit: 8 },
        }]
    );
    let mode = fs::metadata(dir.path().join(FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");
}

#[test]
fn only_a_private_directory_holds_the_store() {
    let dir = private_dir();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750)).unwrap();
    let err = SqliteIntakeStore::open(dir.path()).err().unwrap();
    assert_eq!(
        err.to_string(),
        "cannot use the state directory (it must be yours, mode 700): permission denied"
    );
    assert!(!dir.path().join(FILE).exists());
    assert!(SqliteIntakeStore::open(&dir.path().join("missing")).is_err());
}

#[test]
fn the_store_needs_a_real_directory_and_follows_no_symlink() {
    let dir = private_dir();
    let open = |path: &std::path::Path| SqliteIntakeStore::open(path).err().unwrap().to_string();
    let denied = "cannot use the state directory (it must be yours, mode 700): permission denied";

    // A private regular file is no directory.
    let file = dir.path().join("file");
    fs::write(&file, b"kept").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(open(&file), denied);
    assert_eq!(fs::read(&file).unwrap(), b"kept");

    // A symlink to a private directory is refused as given.
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(open(&link), denied);
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);

    // The store file a symlink to a private file elsewhere: the target stays untouched.
    let target = real.join("elsewhere");
    fs::write(&target, b"").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let state = dir.path().join("state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&target, state.join(FILE)).unwrap();
    assert_eq!(
        open(&state),
        "cannot use the state file (it must be a regular file that you own and can write): cannot open"
    );
    assert_eq!(fs::read(&target).unwrap(), b"");
    assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&real).unwrap().count(), 1);
}

#[test]
fn an_unwritable_state_file_is_reported_as_a_file_problem() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    fs::write(&path, b"").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o400)).unwrap();

    let err = SqliteIntakeStore::open(dir.path()).err().unwrap();
    assert_eq!(
        err.to_string(),
        "cannot use the state file (it must be a regular file that you own and can write): cannot open"
    );
}

#[test]
fn a_directory_above_the_state_that_others_may_change_holds_no_store() {
    let dir = private_dir();
    let shared = dir.path().join("shared");
    let state = shared.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    // Writable by others, who could rename `state` and put their own in its place.
    for mode in [0o777, 0o775] {
        fs::set_permissions(&shared, fs::Permissions::from_mode(mode)).unwrap();
        let err = SqliteIntakeStore::open(&state).err().unwrap();
        assert!(
            err.to_string()
                .starts_with("cannot use the state directory (every directory above it"),
            "{mode:o}: {err}"
        );
        assert!(!state.join(FILE).exists());
    }
    // Sticky, as /tmp is: others may add entries but not rename or remove this one.
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
    drop(SqliteIntakeStore::open(&state).unwrap());
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
    drop(SqliteIntakeStore::open(&state).unwrap());
}

#[test]
fn private_state_reopens_through_a_system_alias_or_a_relative_path() {
    // On macOS /tmp is a symlink to /private/tmp; the store's own directory is still real.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    store
        .accept(&source, &accepted(delivery(1, 1)), b"raw")
        .unwrap();
    drop(store);
    let cwd = std::env::current_dir().unwrap();
    let up = "../".repeat(cwd.components().count() - 1);
    let real = fs::canonicalize(dir.path()).unwrap();
    let relative = std::path::Path::new(&up).join(real.strip_prefix("/").unwrap());
    assert!(relative.is_relative());
    let store = SqliteIntakeStore::open(&relative).unwrap();
    assert_eq!(store.intakes(&source).unwrap()[0].raw, b"raw");
}

#[test]
fn v1_mail_and_history_survive_migration_and_only_the_current_pending_run_can_record() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let source = MailSource::new("hex", "imap.example.com", 993);
    let mail = accepted(delivery(1, 1));
    let failure = refused(delivery(1, 2));
    let raw = b"From: a\r\n\r\nbody \x00\xff";
    {
        let v1 = rusqlite::Connection::open(&path).unwrap();
        v1.execute_batch(include_str!("fixtures/intake-v1.sql"))
            .unwrap();
        v1.execute(
            "INSERT INTO intakes VALUES (?1, ?2, 'pending', ?3, 1, 1, 'ER', ?4, 1)",
            (
                mail.intake.to_bytes(),
                mail.run.to_bytes(),
                source.as_str(),
                raw.as_slice(),
            ),
        )
        .unwrap();
        v1.execute(
            "INSERT INTO acceptance_failures VALUES (?1, ?2, 1, 2, 'too-large', 9, 8, 1)",
            (failure.run.to_bytes(), source.as_str()),
        )
        .unwrap();
        v1.execute(
            "INSERT INTO intake_events VALUES (?1, 'accepted', ?2, ?3, 1)",
            (
                mail.id.to_bytes(),
                mail.intake.to_bytes(),
                mail.run.to_bytes(),
            ),
        )
        .unwrap();
        v1.execute(
            "INSERT INTO intake_events VALUES (?1, 'refused', NULL, ?2, 1)",
            (failure.id.to_bytes(), failure.run.to_bytes()),
        )
        .unwrap();
    }
    {
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let (position, row) = store.next_pending(0).unwrap().unwrap();
        assert_eq!(row.unwrap(), mail.intake);
        assert!(store.next_pending(position).unwrap().is_none());
        assert_eq!(
            store.load_pending(mail.intake).unwrap(),
            Some((mail.run, raw.to_vec()))
        );
        assert_eq!(
            store.intakes(&source).unwrap(),
            [StoredIntake {
                id: mail.intake,
                run: mail.run,
                delivery: mail.delivery,
                category: mail.category,
                state: IntakeState::Pending,
                raw: raw.to_vec(),
            }]
        );
        assert_eq!(
            store.failures(&source).unwrap(),
            [StoredFailure {
                run: failure.run,
                delivery: failure.delivery,
                refusal: failure.refusal,
            }]
        );
        assert!(matches!(
            store.record_extracted(mail.intake, RunId::generate()),
            Err(LedgerError::NotPending)
        ));
        store
            .record_failed(mail.intake, mail.run, IntakeFailure::UnreadableEmail)
            .unwrap();
        assert!(matches!(
            store.record_extracted(mail.intake, mail.run),
            Err(LedgerError::NotPending)
        ));
        assert!(store.next_pending(0).unwrap().is_none());
        assert_eq!(store.load_pending(mail.intake).unwrap(), None);
    }
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    assert_eq!(
        store.intakes(&source).unwrap()[0].state,
        IntakeState::Failed(IntakeFailure::UnreadableEmail)
    );
    drop(store);
    // Events have no public read port yet; compare their exact old payloads in the v1 fixture.
    let db = rusqlite::Connection::open(&path).unwrap();
    let mut statement = db
        .prepare("SELECT id, kind, intake, run, occurred_at FROM intake_events ORDER BY rowid")
        .unwrap();
    let events = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, [u8; 16]>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<[u8; 16]>>(2)?,
                row.get::<_, [u8; 16]>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        events,
        [
            (
                mail.id.to_bytes(),
                "accepted".into(),
                Some(mail.intake.to_bytes()),
                mail.run.to_bytes(),
                1
            ),
            (
                failure.id.to_bytes(),
                "refused".into(),
                None,
                failure.run.to_bytes(),
                1
            ),
        ]
    );
}

#[test]
fn scanning_pending_intakes_advances_past_corruption_in_acceptance_order() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let source = MailSource::new("hex", "imap.example.com", 993);
    let healthy = accepted(delivery(1, 3));
    let later = accepted(delivery(1, 2));
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    assert_eq!(store.last_pending().unwrap(), 0);
    drop(store);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO intakes (id, run, source, uid_validity, uid, category, raw, accepted_at)
             VALUES (zeroblob(16), ?1, ?2, 1, 1, 'ER', X'00', 1)",
            (RunId::generate().to_bytes(), source.as_str()),
        )
        .unwrap();
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let (position, corrupt) = store.next_pending(0).unwrap().unwrap();
    let error = corrupt.unwrap_err();
    assert!(matches!(error, LedgerError::Corrupt("intake id")));
    assert_eq!(error.to_string(), "stored intake id is invalid");
    assert_eq!(store.last_pending().unwrap(), position);

    store.accept(&source, &healthy, b"raw").unwrap();
    let (first, row) = store.next_pending(position).unwrap().unwrap();
    assert_eq!(row.unwrap(), healthy.intake);
    assert_eq!(store.last_pending().unwrap(), first);

    store.accept(&source, &later, b"raw").unwrap();
    let (last, row) = store.next_pending(first).unwrap().unwrap();
    assert_eq!(row.unwrap(), later.intake);
    assert_eq!(store.last_pending().unwrap(), last);
    assert!(store.next_pending(last).unwrap().is_none());

    store.record_extracted(later.intake, later.run).unwrap();
    assert_eq!(store.last_pending().unwrap(), first);
}

#[test]
fn a_late_migration_failure_leaves_the_populated_v1_file_unchanged() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let source = MailSource::new("hex", "imap.example.com", 993);
    let mail = accepted(delivery(1, 1));
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(include_str!("fixtures/intake-v1.sql"))
        .unwrap();
    db.execute(
        "INSERT INTO intakes VALUES (?1, ?2, 'pending', ?3, 1, 1, 'ER', X'00FF', 1)",
        (mail.intake.to_bytes(), mail.run.to_bytes(), source.as_str()),
    )
    .unwrap();
    db.execute(
        "INSERT INTO intake_events VALUES (?1, 'accepted', ?2, ?3, 1)",
        (
            mail.id.to_bytes(),
            mail.intake.to_bytes(),
            mail.run.to_bytes(),
        ),
    )
    .unwrap();
    db.execute_batch("CREATE INDEX pending_intakes ON intakes(uid)")
        .unwrap();
    drop(db);

    let before = fs::read(&path).unwrap();
    assert!(matches!(
        SqliteIntakeStore::open(dir.path()),
        Err(LedgerError::Storage {
            during: "upgrade the schema",
            ..
        })
    ));
    // Includes the original version, table constraints, index, mail and history.
    assert!(
        fs::read(&path).unwrap() == before,
        "the failed upgrade changed the v1 file"
    );
}

#[test]
fn corrupt_run_and_state_are_reported_without_row_values() {
    let source = MailSource::new("hex", "imap.example.com", 993);
    for (corruption, field, pending) in [
        ("run = zeroblob(16)", "run id", true),
        ("state = 'failed'", "Intake failure cause", false),
        (
            "state = 'failed', cause = 'private value'",
            "Intake failure cause",
            false,
        ),
        ("cause = 'no-documents'", "Intake state", false),
    ] {
        let dir = private_dir();
        let mail = accepted(delivery(1, 1));
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        store.accept(&source, &mail, b"private mail").unwrap();
        drop(store);
        rusqlite::Connection::open(dir.path().join(FILE))
            .unwrap()
            .execute_batch(&format!(
                "PRAGMA ignore_check_constraints = ON; UPDATE intakes SET {corruption}"
            ))
            .unwrap();

        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let assert_corrupt = |error: LedgerError| {
            assert!(matches!(error, LedgerError::Corrupt(actual) if actual == field));
            assert_eq!(error.to_string(), format!("stored {field} is invalid"));
        };
        assert_corrupt(store.intakes(&source).unwrap_err());
        if pending {
            assert_corrupt(store.load_pending(mail.intake).unwrap_err());
        }
    }
}

#[test]
fn a_nonempty_version_zero_file_is_refused_unchanged_even_with_an_upgrade() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE preserved (value TEXT)")
        .unwrap();
    let before = fs::read(&path).unwrap();

    assert!(matches!(
        SqliteIntakeStore::open(dir.path()),
        Err(LedgerError::UnsupportedSchema {
            found: 0,
            expected: 2
        })
    ));
    assert!(
        fs::read(&path).unwrap() == before,
        "Intake file was changed"
    );
}

#[test]
fn another_schema_version_is_refused_unchanged() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE preserved (value TEXT); INSERT INTO preserved VALUES ('kept'); PRAGMA user_version = 9")
        .unwrap();
    let before = fs::read(&path).unwrap();
    assert!(matches!(
        SqliteIntakeStore::open(dir.path()),
        Err(LedgerError::UnsupportedSchema {
            found: 9,
            expected: 2
        })
    ));
    assert!(
        fs::read(&path).unwrap() == before,
        "unsupported Intake file was changed"
    );
}
