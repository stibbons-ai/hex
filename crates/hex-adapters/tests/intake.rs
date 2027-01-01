//! Intake store contract: an outcome per delivery, committed atomically with its event,
//! readable after reopening, never replaced, and only in a private directory.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use hex_adapters::intake::{FILE, SqliteIntakeStore, StoredFailure, StoredIntake};
use hex_application::{IntakeStore, IntakeWork, LedgerError, Recorded};
use hex_domain::{
    AcceptanceFailed, Category, DocumentConsumer, DocumentId, DocumentReceived, EventId,
    IntakeAccepted, IntakeFailure, IntakeId, IntakeState, MailDelivery, MailSource, OccurredAt,
    PartPosition, Refusal, RunId, Uid, UidValidity,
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

fn accepted(delivery: MailDelivery, raw: &[u8]) -> IntakeAccepted {
    IntakeAccepted {
        id: EventId::generate(),
        intake: IntakeId::derive(raw),
        run: RunId::generate(),
        delivery,
        category: Category::Er,
        at: OccurredAt::from_unix_millis(1),
    }
}

fn hand_off(store: &SqliteIntakeStore, intake: IntakeId, part: u32, at: OccurredAt) -> DocumentId {
    let document = DocumentId::derive(intake, PartPosition::new(part));
    store
        .hand_off(&DocumentReceived {
            id: EventId::generate(),
            document,
            intake,
            at,
        })
        .unwrap();
    document
}

#[test]
fn completing_an_intake_scrubs_inline_and_overflow_raw_bytes_while_open() {
    const SENTINEL: &[u8] = b"private-raw-email-sentinel";
    for copies in [1, 4096] {
        let dir = private_dir();
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let source = MailSource::new("hex", "imap.example.com", 993);
        let raw = SENTINEL.repeat(copies);
        let event = accepted(delivery(1, 1), &raw);
        store.accept(&source, &event, &raw).unwrap();
        store
            .hand_off(&DocumentReceived {
                id: EventId::generate(),
                document: DocumentId::derive(event.intake, PartPosition::new(1)),
                intake: event.intake,
                at: OccurredAt::from_unix_millis(2),
            })
            .unwrap();
        let path = dir.path().join(FILE);
        let contains_raw = |bytes: &[u8]| bytes.windows(SENTINEL.len()).any(|w| w == SENTINEL);
        let before = fs::read(&path).unwrap();
        assert!(contains_raw(&before), "missing positive control: {copies}");
        assert!(matches!(
            store.record_extracted(event.intake, RunId::generate()),
            Err(LedgerError::NotPending)
        ));
        assert_eq!(
            store.load_pending(event.intake).unwrap(),
            Some((event.run, raw))
        );

        store.record_extracted(event.intake, event.run).unwrap();
        let after = fs::read(&path).unwrap();
        assert!(!contains_raw(&after), "raw bytes in database: {copies}");
        let journal = fs::read(dir.path().join(format!("{FILE}-journal"))).unwrap();
        assert!(!contains_raw(&journal), "raw bytes in journal: {copies}");
        if copies > 1 {
            assert!(before.len() - after.len() > SENTINEL.len() * (copies - 300));
        }
    }
}

#[test]
fn document_registration_rolls_back_both_event_and_handoffs_and_replay_fills_gaps() {
    use DocumentConsumer::{Filing, Forwarding};

    let dir = private_dir();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let path = dir.path().join(FILE);
    let raw = b"private email";
    let mail = accepted(delivery(1, 1), raw);
    let first = DocumentReceived {
        id: EventId::generate(),
        document: DocumentId::derive(mail.intake, PartPosition::new(1)),
        intake: mail.intake,
        at: OccurredAt::from_unix_millis(12),
    };
    let second = DocumentReceived {
        id: EventId::generate(),
        document: DocumentId::derive(mail.intake, PartPosition::new(2)),
        ..first
    };
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    store.accept(&source, &mail, raw).unwrap();
    drop(store);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_forwarding BEFORE INSERT ON document_handoffs
             WHEN new.consumer = 'forwarding'
             BEGIN SELECT RAISE(ABORT, 'no forwarding'); END;",
        )
        .unwrap();

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    assert!(store.hand_off(&first).is_err());
    assert!(store.document_handoffs().unwrap().is_empty());
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    let count: i64 = db
        .query_row("SELECT count(*) FROM document_handoffs", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    db.execute_batch("DROP TRIGGER refuse_forwarding").unwrap();
    drop(db);

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    store.hand_off(&first).unwrap();
    store.hand_off(&second).unwrap();
    assert_eq!(
        store.document_handoffs().unwrap(),
        [
            (first, vec![Filing, Forwarding]),
            (second, vec![Filing, Forwarding])
        ]
    );
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert!(
        db.execute("UPDATE document_events SET occurred_at = 0", [])
            .is_err()
    );
    // Prove the immutability trigger, not just the handoff's foreign key.
    db.pragma_update(None, "foreign_keys", false).unwrap();
    assert!(db.execute("DELETE FROM document_events", []).is_err());
    db.execute(
        "DELETE FROM document_handoffs WHERE document = ?1 AND consumer = 'forwarding'",
        [first.document.to_bytes()],
    )
    .unwrap();
    drop(db);

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    assert_eq!(
        store.document_handoffs().unwrap(),
        [(first, vec![Filing]), (second, vec![Filing, Forwarding])]
    );
    store
        .hand_off(&DocumentReceived {
            id: EventId::generate(),
            at: OccurredAt::from_unix_millis(13),
            ..first
        })
        .unwrap();
    assert_eq!(
        store.document_handoffs().unwrap(),
        [
            (first, vec![Filing, Forwarding]),
            (second, vec![Filing, Forwarding])
        ]
    );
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
    let first = accepted(delivery(1, 1), &raw);
    let failure = refused(delivery(1, 2));
    {
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let want = Recorded::Accepted {
            intake: first.intake,
            run: first.run,
            category: Category::Er,
            repeat: false,
        };
        assert_eq!(store.accept(&source, &first, &raw).unwrap(), want);
        // Repeating the delivery, as after a crash before its move, keeps the first outcome.
        assert_eq!(
            store
                .accept(&source, &accepted(delivery(1, 1), b"other"), b"other")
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
                .accept(&source, &accepted(delivery(1, 2), &raw), &raw)
                .unwrap(),
            refusal
        );

        assert_eq!(store.recorded(&other, delivery(1, 1)).unwrap(), None);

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
            category: Category::Er,
            repeat: false,
        })
    );
    let intakes = store.intakes(&source).unwrap();
    assert_eq!(intakes.len(), 1);
    assert_eq!(
        intakes[0],
        StoredIntake {
            id: first.intake,
            run: first.run,
            delivery: delivery(1, 1),
            category: Category::Er,
            state: IntakeState::Pending,
            raw: Some(raw),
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
fn repeats_under_new_uid_validity_or_source_keep_the_original_intake_and_run() {
    let dir = private_dir();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let alternate = MailSource::new("hex", "IMAP.example.com", 993);
    let raw = b"Message-ID: <repeat@example.test>\r\n\r\nfirst";
    let repeat = b"Message-ID: repeat@example.test\r\n\r\ndifferent";
    let first = accepted(delivery(1, 1), raw);
    let deliveries = [
        (&source, delivery(1, 2)),
        (&source, delivery(2, 1)),
        (&alternate, delivery(1, 1)),
    ];
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let original = store.accept(&source, &first, raw).unwrap();
    for (account, key) in deliveries {
        let outcome = store
            .accept(account, &accepted(key, repeat), repeat)
            .unwrap();
        assert!(matches!(outcome, Recorded::Accepted { intake, run, .. }
            if intake == first.intake && run == first.run));
        assert_ne!(outcome, original, "a repeat is distinguishable");
    }
    drop(store);

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let other = MailSource::new("hex", "imap.example.org", 993);
    for (coordinate, account, key) in [
        ("source", &other, delivery(1, 2)),
        ("UIDVALIDITY", &source, delivery(3, 2)),
        ("UID", &source, delivery(1, 3)),
    ] {
        assert_eq!(store.recorded(account, key).unwrap(), None, "{coordinate}");
    }
    for (account, key) in deliveries {
        let outcome = store.recorded(account, key).unwrap().unwrap();
        assert!(matches!(outcome, Recorded::Accepted { intake, run, .. }
            if intake == first.intake && run == first.run));
        assert_ne!(outcome, original);
        assert_eq!(store.refuse(account, &refused(key)).unwrap(), outcome);
    }
    assert!(store.intakes(&alternate).unwrap().is_empty());
    assert_eq!(
        store.intakes(&source).unwrap(),
        [StoredIntake {
            id: first.intake,
            run: first.run,
            delivery: first.delivery,
            category: first.category,
            state: IntakeState::Pending,
            raw: Some(raw.to_vec()),
        }]
    );
    drop(store);

    let db = rusqlite::Connection::open(dir.path().join(FILE)).unwrap();
    let mut statement = db
        .prepare("SELECT id, kind, intake, run FROM intake_events")
        .unwrap();
    let events = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, [u8; 16]>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<[u8; 16]>>(2)?,
                row.get::<_, [u8; 16]>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        events,
        [(
            first.id.to_bytes(),
            "accepted".into(),
            Some(first.intake.to_bytes()),
            first.run.to_bytes(),
        )]
    );
}

#[test]
fn a_failed_repeat_insert_leaves_the_delivery_unrecorded() {
    let dir = private_dir();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let raw = b"Message-ID: <repeat@example.test>\r\n\r\nbody";
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let first = accepted(delivery(1, 1), raw);
    let original = store.accept(&source, &first, raw).unwrap();
    drop(store);
    // FAIL preserves the statement's writes until the transaction rolls them back.
    rusqlite::Connection::open(dir.path().join(FILE))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_repeat AFTER INSERT ON repeat_deliveries
             BEGIN SELECT RAISE(FAIL, 'fixture failure'); END;",
        )
        .unwrap();

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let repeat = accepted(delivery(1, 2), raw);
    assert!(matches!(
        store.accept(&source, &repeat, raw),
        Err(LedgerError::Storage {
            during: "accept the email",
            cause: hex_application::StorageCause::Constraint,
        })
    ));
    assert_eq!(store.recorded(&source, repeat.delivery).unwrap(), None);
    assert_eq!(
        store.recorded(&source, first.delivery).unwrap(),
        Some(original)
    );
}

#[test]
fn repeats_leave_terminal_extraction_outcomes_unchanged() {
    let dir = private_dir();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    for (uid, raw, expected) in [
        (1, b"\r\nextracted".as_slice(), IntakeState::Extracted),
        (
            2,
            b"\r\nfailed".as_slice(),
            IntakeState::Failed(IntakeFailure::UnreadableEmail),
        ),
    ] {
        let first = accepted(delivery(1, uid), raw);
        store.accept(&source, &first, raw).unwrap();
        match expected {
            IntakeState::Extracted => store.record_extracted(first.intake, first.run).unwrap(),
            IntakeState::Failed(cause) => {
                store.record_failed(first.intake, first.run, cause).unwrap()
            }
            IntakeState::Pending => unreachable!(),
        }

        let repeat = accepted(delivery(2, uid), raw);
        let outcome = Recorded::Accepted {
            intake: first.intake,
            run: first.run,
            category: first.category,
            repeat: true,
        };
        assert_eq!(store.accept(&source, &repeat, raw).unwrap(), outcome);
        assert_eq!(
            store.recorded(&source, repeat.delivery).unwrap(),
            Some(outcome)
        );
        let intakes = store.intakes(&source).unwrap();
        let found = &intakes[(uid - 1) as usize];
        assert_eq!(
            (found.state, found.raw.as_deref()),
            (
                expected,
                (expected != IntakeState::Extracted).then_some(raw)
            )
        );
    }
    assert!(store.next_pending(0).unwrap().is_none());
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
        .accept(&source, &accepted(delivery(1, 1), b"raw"), b"raw")
        .unwrap();
    drop(store);
    let cwd = std::env::current_dir().unwrap();
    let up = "../".repeat(cwd.components().count() - 1);
    let real = fs::canonicalize(dir.path()).unwrap();
    let relative = std::path::Path::new(&up).join(real.strip_prefix("/").unwrap());
    assert!(relative.is_relative());
    let store = SqliteIntakeStore::open(&relative).unwrap();
    assert_eq!(
        store.intakes(&source).unwrap()[0].raw.as_deref(),
        Some(&b"raw"[..])
    );
}

#[test]
fn only_the_current_pending_run_can_record() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let source = MailSource::new("hex", "imap.example.com", 993);
    let raw = b"From: a\r\n\r\nbody \x00\xff";
    let mail = accepted(delivery(1, 1), raw);
    let failure = refused(delivery(1, 2));
    {
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        store.accept(&source, &mail, raw).unwrap();
        store.refuse(&source, &failure).unwrap();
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
                raw: Some(raw.to_vec()),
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
    let db = rusqlite::Connection::open(&path).unwrap();
    // Reject either inconsistent state even outside the adapter's update methods.
    for sql in [
        "UPDATE intakes SET state = 'extracted', cause = NULL",
        "UPDATE intakes SET raw = NULL",
    ] {
        let error = db.execute(sql, []).unwrap_err();
        assert_eq!(
            error.sqlite_error().unwrap().extended_code.get(),
            rusqlite::ffi::SQLITE_CONSTRAINT_CHECK
        );
    }
    // Extraction must not change the acceptance and refusal history.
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
    let healthy = accepted(delivery(1, 3), b"\r\nhealthy");
    let later = accepted(delivery(1, 2), b"\r\nlater");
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

    store.accept(&source, &healthy, b"\r\nhealthy").unwrap();
    let (first, row) = store.next_pending(position).unwrap().unwrap();
    assert_eq!(row.unwrap(), healthy.intake);
    assert_eq!(store.last_pending().unwrap(), first);

    store.accept(&source, &later, b"\r\nlater").unwrap();
    let (last, row) = store.next_pending(first).unwrap().unwrap();
    assert_eq!(row.unwrap(), later.intake);
    assert_eq!(store.last_pending().unwrap(), last);
    assert!(store.next_pending(last).unwrap().is_none());

    store.record_extracted(later.intake, later.run).unwrap();
    assert_eq!(store.last_pending().unwrap(), first);
}

#[test]
fn corrupt_run_and_state_are_reported_without_row_values() {
    let source = MailSource::new("hex", "imap.example.com", 993);
    for (corruption, field) in [
        ("run = zeroblob(16)", "run id"),
        ("category = 'private value'", "category"),
        ("state = 'failed'", "Intake failure cause"),
        (
            "state = 'failed', cause = 'private value'",
            "Intake failure cause",
        ),
        ("cause = 'no-documents'", "Intake state"),
    ] {
        let dir = private_dir();
        let mail = accepted(delivery(1, 1), b"private mail");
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
        if field == "run id" {
            assert_corrupt(store.load_pending(mail.intake).unwrap_err());
        }
        if matches!(field, "run id" | "category") {
            let repeat = accepted(delivery(2, 2), b"private mail");
            assert_corrupt(store.accept(&source, &repeat, b"private mail").unwrap_err());
            drop(store);
            let db = rusqlite::Connection::open(dir.path().join(FILE)).unwrap();
            let repeats: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM repeat_deliveries WHERE source = ?1 AND uid_validity = ?2 AND uid = ?3",
                    (source.as_str(), repeat.delivery.validity.get(), repeat.delivery.uid.get()),
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(repeats, 0);
        }
    }
}

#[test]
fn a_zero_byte_file_can_be_initialized() {
    let dir = private_dir();
    fs::File::create(dir.path().join(FILE)).unwrap();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let raw = b"mail";
    let mail = accepted(delivery(1, 1), raw);
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    assert_eq!(
        store.accept(&source, &mail, raw).unwrap(),
        Recorded::Accepted {
            intake: mail.intake,
            run: mail.run,
            category: Category::Er,
            repeat: false,
        }
    );
}

#[test]
fn other_intake_schema_versions_are_refused_unchanged() {
    for (version, header_only) in [
        (0, true),
        (0, false),
        (1, false),
        (2, false),
        (3, false),
        (4, false),
        (6, false),
    ] {
        let dir = private_dir();
        let path = dir.path().join(FILE);
        let db = rusqlite::Connection::open(&path).unwrap();
        if header_only {
            db.pragma_update(None, "application_id", 1234).unwrap();
        } else {
            db.execute_batch(
                "CREATE TABLE preserved (value TEXT); INSERT INTO preserved VALUES ('kept')",
            )
            .unwrap();
            db.pragma_update(None, "user_version", version).unwrap();
        }
        drop(db);

        let documents = dir.path().join("documents.sqlite");
        fs::write(&documents, b"existing documents").unwrap();
        let before = fs::read(&path).unwrap();
        let error = SqliteIntakeStore::open(dir.path())
            .err()
            .unwrap_or_else(|| panic!("opened populated schema version {version}"));
        let mut expected =
            format!("stored schema version {version} is not supported (this build reads 5)");
        if matches!(version, 1..=4) {
            expected.push_str("; stop hex and remove intake.sqlite and documents.sqlite together");
        } else {
            assert!(matches!(
                error,
                LedgerError::UnsupportedSchema { found, expected: 5 } if found == version
            ));
        }
        assert_eq!(error.to_string(), expected);
        assert!(
            fs::read(path).unwrap() == before,
            "version {version} changed"
        );
        assert_eq!(fs::read(documents).unwrap(), b"existing documents");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}

#[test]
fn obsolete_intake_versions_in_the_wal_are_refused_unchanged() {
    for version in [1, 2, 3, 4] {
        let source = private_dir();
        let source_db = source.path().join(FILE);
        let db = rusqlite::Connection::open(&source_db).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE preserved (value TEXT);
             INSERT INTO preserved VALUES ('kept');",
        )
        .unwrap();
        db.pragma_update(None, "user_version", version).unwrap();

        // Copy both files before the writer closes and checkpoints the committed version.
        let dir = private_dir();
        let path = dir.path().join(FILE);
        let wal_name = format!("{FILE}-wal");
        let wal = dir.path().join(&wal_name);
        let before = fs::read(source_db).unwrap();
        let wal_before = fs::read(source.path().join(wal_name)).unwrap();
        fs::write(&path, &before).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&wal, &wal_before).unwrap();
        drop(db);

        // SQLite's database header stores user_version as four big-endian bytes at offset 60.
        assert_eq!(&before[60..64], &[0; 4], "version is already checkpointed");
        let error = SqliteIntakeStore::open(dir.path())
            .err()
            .unwrap_or_else(|| panic!("opened obsolete schema version {version}"));
        assert_eq!(
            error.to_string(),
            format!(
                "stored schema version {version} is not supported (this build reads 5); \
                 stop hex and remove intake.sqlite and documents.sqlite together"
            )
        );
        assert!(
            fs::read(path).unwrap() == before,
            "version {version}: database changed"
        );
        assert!(
            fs::read(wal).unwrap() == wal_before,
            "version {version}: WAL changed"
        );
    }
}

#[test]
fn an_obsolete_intake_store_is_refused_after_rollback_journal_recovery() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA page_size = 1024;
         PRAGMA journal_mode = DELETE;
         CREATE TABLE preserved (value TEXT);
         WITH RECURSIVE seq(n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM seq WHERE n < 64)
         INSERT INTO preserved SELECT hex(zeroblob(450)) FROM seq;
         PRAGMA user_version = 1;",
    )
    .unwrap();
    let committed = fs::read(&path).unwrap();

    // Force dirty pages to spill, then copy both files before the transaction can roll back.
    db.execute_batch(
        "PRAGMA cache_size = 2;
         PRAGMA cache_spill = ON;
         BEGIN;
         UPDATE preserved SET value = replace(value, '0', '1');",
    )
    .unwrap();
    let interrupted = private_dir();
    let copy = interrupted.path().join(FILE);
    fs::copy(path, &copy).unwrap();
    let journal = format!("{FILE}-journal");
    let journal_bytes =
        fs::copy(dir.path().join(&journal), interrupted.path().join(&journal)).unwrap();
    assert!(journal_bytes > 0, "empty rollback journal");
    assert!(
        fs::read(&copy).unwrap() != committed,
        "dirty pages did not spill"
    );

    let error = SqliteIntakeStore::open(interrupted.path())
        .err()
        .expect("opened obsolete Intake store");
    assert!(
        matches!(
            error,
            LedgerError::ObsoleteIntakeSchema {
                found: 1,
                expected: 5
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "stored schema version 1 is not supported (this build reads 5); stop hex and remove intake.sqlite and documents.sqlite together"
    );
    assert!(
        fs::read(&copy).unwrap() == committed,
        "committed bytes were not restored"
    );
    assert!(!interrupted.path().join(format!("{FILE}-wal")).exists());
    let recovered = rusqlite::Connection::open(&copy).unwrap();
    let version: i64 = recovered
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1);
}

#[test]
fn an_unrecorded_forwarding_outcome_survives_reopening_beside_a_corrupt_row() {
    use hex_application::forwarding::{ForwardingAttempt, ForwardingStore, PendingForwarding};
    use hex_domain::ForwardingTarget::SevDesk;

    let dir = private_dir();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let mail = accepted(delivery(1, 1), b"raw");
    store.accept(&source, &mail, b"raw").unwrap();
    let at = OccurredAt::from_unix_millis;
    let [healthy, corrupt, bad_id] =
        [1, 2, 3].map(|part| hand_off(&store, mail.intake, part, at(10)));
    let begin = |document, attempt, due, next| {
        let run = RunId::generate();
        let pending = PendingForwarding {
            document,
            attempt,
            due: at(due),
        };
        store
            .begin_forwarding(SevDesk, pending, run, at(due), at(next))
            .unwrap();
        run
    };
    let stale = begin(healthy, None, 10, 100);
    let run = begin(
        healthy,
        Some(ForwardingAttempt {
            run: stale,
            count: 1,
        }),
        100,
        200,
    );
    assert!(matches!(
        store.defer_forwarding(SevDesk, healthy, stale, at(900)),
        Err(LedgerError::NotPending)
    ));
    begin(corrupt, None, 10, 50);
    drop(store);
    let db = rusqlite::Connection::open(dir.path().join(FILE)).unwrap();
    db.execute(
        "UPDATE forwarding SET run = zeroblob(16) WHERE document = ?1",
        [corrupt.to_bytes()],
    )
    .unwrap();
    db.pragma_update(None, "foreign_keys", false).unwrap();
    let rowid: i64 = db
        .query_row(
            "UPDATE document_handoffs SET document = x'70726976617465'
             WHERE document = ?1 AND consumer = 'forwarding' RETURNING rowid",
            [bad_id.to_bytes()],
            |row| row.get(0),
        )
        .unwrap();
    drop(db);

    use hex_application::forwarding::PendingForwardingError::{Document, Handoff};
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let rows = store.pending_forwarding(SevDesk).unwrap();
    let [
        Err(bad_handoff @ Handoff(actual_rowid, LedgerError::Corrupt("Document ID"))),
        Err(bad_run @ Document(id, LedgerError::Corrupt("Forwarding run"))),
        Ok(row),
    ] = rows.as_slice()
    else {
        panic!("expected two corrupt rows, then their sibling: {rows:?}");
    };
    assert_eq!((*actual_rowid, *id), (rowid, corrupt));
    assert_eq!(
        bad_handoff.to_string(),
        format!("(handoff rowid {rowid}): stored Document ID is invalid")
    );
    assert_eq!(
        bad_run.to_string(),
        format!("{corrupt}: stored Forwarding run is invalid")
    );
    assert_eq!(
        *row,
        PendingForwarding {
            document: healthy,
            attempt: Some(ForwardingAttempt { run, count: 2 }),
            due: at(200),
        }
    );
}

#[test]
fn malformed_forwarding_fields_are_rejected_or_reported_without_row_values() {
    use hex_application::forwarding::{ForwardingStore, PendingForwarding, PendingForwardingError};
    use hex_domain::{ForwardingFailure, ForwardingTarget::SevDesk};

    let source = MailSource::new("hex", "imap.example.com", 993);
    let at = OccurredAt::from_unix_millis(10);
    let metadata_cases = [
        (
            "run = x'550e8400e29b41d4a716446655440000'",
            "Forwarding run",
            true,
        ),
        ("attempts = 0", "Forwarding attempt count", false),
        ("attempts = 9", "Forwarding attempt count", false),
        ("due_at = -99", "Forwarding due time", false),
    ];
    let state_cases = [
        ("state = 'private state'", "Forwarding state", false),
        ("state = 'failed'", "Forwarding failure", false),
        (
            "state = 'failed', cause = 'private cause'",
            "Forwarding failure",
            false,
        ),
        ("cause = 'rejected'", "Forwarding state", false),
        (
            "state = 'succeeded', cause = 'rejected'",
            "Forwarding state",
            false,
        ),
    ];
    let cases = [None, Some(None), Some(Some(ForwardingFailure::Expired))]
        .into_iter()
        .flat_map(|finished| metadata_cases.map(|case| (finished, case)))
        .chain(state_cases.map(|case| (None, case)));
    for (finished, (corruption, field, passes_checks)) in cases {
        let dir = private_dir();
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let mail = accepted(delivery(1, 1), b"raw");
        store.accept(&source, &mail, b"raw").unwrap();
        let document = hand_off(&store, mail.intake, 1, at);
        let run = RunId::generate();
        store
            .begin_forwarding(
                SevDesk,
                PendingForwarding {
                    document,
                    attempt: None,
                    due: at,
                },
                run,
                at,
                at,
            )
            .unwrap();
        if let Some(failure) = finished {
            store
                .finish_forwarding(SevDesk, document, run, failure)
                .unwrap();
        }
        drop(store);

        let db = rusqlite::Connection::open(dir.path().join(FILE)).unwrap();
        let update = format!("UPDATE forwarding SET {corruption}");
        if !passes_checks {
            let error = db.execute(&update, []).unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::ConstraintViolation),
                "{error:?}"
            );
            db.pragma_update(None, "ignore_check_constraints", true)
                .unwrap();
        }
        db.execute(&update, []).unwrap();
        drop(db);

        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let assert_corrupt = |error: &LedgerError| {
            assert!(
                matches!(error, LedgerError::Corrupt(actual) if *actual == field),
                "{error:?}"
            );
            assert_eq!(error.to_string(), format!("stored {field} is invalid"));
        };
        assert_corrupt(&store.forwarding_state(SevDesk, document).unwrap_err());
        let rows = store.pending_forwarding(SevDesk).unwrap();
        let [Err(PendingForwardingError::Document(id, error))] = rows.as_slice() else {
            panic!("{finished:?}, {corruption}: expected a corrupt row, got {rows:?}");
        };
        assert_eq!(*id, document);
        assert_corrupt(error);
    }
}

#[test]
fn forwarding_reads_only_its_own_handoff() {
    use hex_application::forwarding::{ForwardingStore, PendingForwarding};
    use hex_domain::ForwardingTarget::SevDesk;

    let dir = private_dir();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let mail = accepted(delivery(1, 1), b"raw");
    store.accept(&source, &mail, b"raw").unwrap();
    let at = OccurredAt::from_unix_millis(10);
    let [forwarded, filed] = [1, 2].map(|part| hand_off(&store, mail.intake, part, at));
    drop(store);
    let db = rusqlite::Connection::open(dir.path().join(FILE)).unwrap();
    for (document, consumer) in [(forwarded, "filing"), (filed, "forwarding")] {
        let deleted = db
            .execute(
                "DELETE FROM document_handoffs WHERE document = ?1 AND consumer = ?2",
                (document.to_bytes(), consumer),
            )
            .unwrap();
        assert_eq!(deleted, 1);
    }
    drop(db);

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let first = |document| PendingForwarding {
        document,
        attempt: None,
        due: at,
    };
    let rows = store.pending_forwarding(SevDesk).unwrap();
    let [Ok(row)] = rows.as_slice() else {
        panic!("expected only the forwarding handoff: {rows:?}");
    };
    assert_eq!(*row, first(forwarded));
    let claim =
        |document| store.begin_forwarding(SevDesk, first(document), RunId::generate(), at, at);
    claim(forwarded).unwrap();
    assert!(matches!(claim(filed), Err(LedgerError::NotPending)));
    assert_eq!(store.forwarding_state(SevDesk, filed).unwrap(), None);
}

#[test]
fn early_stale_and_finished_forwarding_claims_change_nothing() {
    use hex_adapters::intake::ForwardingState;
    use hex_application::forwarding::{ForwardingAttempt, ForwardingStore, PendingForwarding};
    use hex_domain::{ForwardingFailure, ForwardingTarget::SevDesk};

    let dir = private_dir();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let mail = accepted(delivery(1, 1), b"raw");
    store.accept(&source, &mail, b"raw").unwrap();
    let at = OccurredAt::from_unix_millis;
    for (part, failure) in [(1, None), (2, Some(ForwardingFailure::Rejected))] {
        let document = hand_off(&store, mail.intake, part, at(10));
        let state = || store.forwarding_state(SevDesk, document).unwrap();
        let claim = |attempt, run, now| {
            let pending = PendingForwarding {
                document,
                attempt,
                due: at(10),
            };
            store.begin_forwarding(SevDesk, pending, run, at(now), at(100))
        };
        let refused = |result| {
            assert!(matches!(result, Err(LedgerError::NotPending)), "{result:?}");
        };
        refused(claim(None, RunId::generate(), 9));
        assert_eq!(state(), None);

        let run = RunId::generate();
        claim(None, run, 10).unwrap();
        let current = ForwardingAttempt { run, count: 1 };
        let pending = Some((current, at(100), ForwardingState::Pending));
        for stale in [
            ForwardingAttempt {
                run: RunId::generate(),
                count: 1,
            },
            ForwardingAttempt { run, count: 2 },
        ] {
            refused(claim(Some(stale), RunId::generate(), 100));
            assert_eq!(state(), pending);
        }

        store
            .finish_forwarding(SevDesk, document, run, failure)
            .unwrap();
        let finished = failure.map_or(ForwardingState::Succeeded, ForwardingState::Failed);
        refused(claim(Some(current), RunId::generate(), 100));
        refused(claim(None, RunId::generate(), 100));
        refused(store.defer_forwarding(SevDesk, document, run, at(200)));
        assert_eq!(state(), Some((current, at(100), finished)));
    }
}

#[test]
fn forwarding_is_per_target_guarded_bounded_and_durable() {
    use std::time::Duration;

    use hex_adapters::clock::SystemClock;
    use hex_adapters::documents::SqliteDocumentStore;
    use hex_adapters::intake::ForwardingState;
    use hex_application::Document;
    use hex_application::forwarding::{
        ForwardDocument, ForwardingAttempt, ForwardingOutcome, ForwardingStore, PendingForwarding,
        SendDocument, SendError,
    };
    use hex_domain::{
        ForwardingFailure,
        ForwardingTarget::{Paperless, SevDesk},
    };

    let dir = private_dir();
    let source = MailSource::new("hex", "imap.example.com", 993);
    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let mail = accepted(delivery(1, 1), b"raw");
    store.accept(&source, &mail, b"raw").unwrap();
    let at = OccurredAt::from_unix_millis;
    let first = hand_off(&store, mail.intake, 1, at(20));
    let second = hand_off(&store, mail.intake, 2, at(10));
    let pending = |store: &SqliteIntakeStore, target| {
        store
            .pending_forwarding(target)
            .unwrap()
            .into_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
    };
    let snapshot = pending(&store, SevDesk);
    assert_eq!(
        snapshot.iter().map(|row| row.document).collect::<Vec<_>>(),
        [second, first]
    );
    assert_eq!(snapshot, pending(&store, Paperless));
    let before = snapshot[0];
    let initial = RunId::generate();
    store
        .begin_forwarding(SevDesk, before, initial, at(21), at(100))
        .unwrap();
    assert!(matches!(
        store.begin_forwarding(SevDesk, before, RunId::generate(), at(21), at(100)),
        Err(LedgerError::NotPending)
    ));
    let after = pending(&store, SevDesk)[1];
    assert_eq!(after.due, at(100));
    store
        .defer_forwarding(SevDesk, second, initial, at(150))
        .unwrap();
    drop(store);

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let deferred = pending(&store, SevDesk)[1];
    assert_eq!(
        deferred,
        PendingForwarding {
            due: at(150),
            ..after
        }
    );
    assert_eq!(
        deferred.attempt,
        Some(ForwardingAttempt {
            run: initial,
            count: 1
        })
    );
    assert!(matches!(
        store.begin_forwarding(SevDesk, deferred, RunId::generate(), at(100), at(200)),
        Err(LedgerError::NotPending)
    ));
    let replacement = RunId::generate();
    store
        .begin_forwarding(SevDesk, deferred, replacement, at(150), at(200))
        .unwrap();
    assert!(matches!(
        store.finish_forwarding(SevDesk, second, initial, None),
        Err(LedgerError::NotPending)
    ));
    store
        .finish_forwarding(SevDesk, second, replacement, None)
        .unwrap();
    assert!(matches!(
        store.finish_forwarding(
            SevDesk,
            second,
            replacement,
            Some(ForwardingFailure::Rejected)
        ),
        Err(LedgerError::NotPending)
    ));
    assert_eq!(pending(&store, SevDesk), [snapshot[1]]);
    assert_eq!(pending(&store, Paperless), snapshot);
    drop(store);

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    assert_eq!(pending(&store, SevDesk), [snapshot[1]]);
    assert_eq!(
        store.forwarding_state(SevDesk, second).unwrap().unwrap().2,
        ForwardingState::Succeeded
    );
    let sibling_run = RunId::generate();
    store
        .begin_forwarding(Paperless, snapshot[1], sibling_run, at(20), at(100))
        .unwrap();
    store
        .finish_forwarding(Paperless, first, sibling_run, None)
        .unwrap();
    for count in 1..=8 {
        let current = pending(&store, Paperless)[0];
        let run = RunId::generate();
        store
            .begin_forwarding(Paperless, current, run, at(100), at(100))
            .unwrap();
        assert_eq!(
            store
                .forwarding_state(Paperless, second)
                .unwrap()
                .unwrap()
                .0
                .count,
            count
        );
    }
    let current = pending(&store, Paperless)[0];
    assert!(matches!(
        store.begin_forwarding(Paperless, current, RunId::generate(), at(100), at(101)),
        Err(LedgerError::NotPending)
    ));
    let eighth = current.attempt.unwrap();
    drop(store);

    let store = SqliteIntakeStore::open(dir.path()).unwrap();
    let current = pending(&store, Paperless)[0];
    struct MustNotSend;
    impl SendDocument for MustNotSend {
        fn send(&self, _: DocumentId, _: &Document<'_>, _: OccurredAt) -> Result<(), SendError> {
            panic!("exhausted Document was sent");
        }
    }
    let documents = SqliteDocumentStore::open(dir.path()).unwrap();
    let (run, outcome) = ForwardDocument {
        store: &store,
        documents: &documents,
        sender: &MustNotSend,
        clock: &SystemClock,
        target: Paperless,
        retention: Duration::from_secs(86_400),
    }
    .forward(current)
    .unwrap();
    assert_eq!(run, eighth.run);
    assert!(matches!(
        outcome,
        ForwardingOutcome::Failed {
            failure: ForwardingFailure::Exhausted,
            error: None
        }
    ));
    let (attempt, _, state) = store.forwarding_state(Paperless, second).unwrap().unwrap();
    assert_eq!(
        attempt,
        ForwardingAttempt {
            run: eighth.run,
            count: 8
        }
    );
    assert_eq!(state, ForwardingState::Failed(ForwardingFailure::Exhausted));
    assert!(pending(&store, Paperless).is_empty());

    for (part, failure) in [
        ForwardingFailure::Unauthorized,
        ForwardingFailure::Rejected,
        ForwardingFailure::Expired,
        ForwardingFailure::Missing,
    ]
    .into_iter()
    .enumerate()
    {
        let document = hand_off(&store, mail.intake, part as u32 + 3, at(10));
        let current = pending(&store, Paperless)[0];
        let run = RunId::generate();
        store
            .begin_forwarding(Paperless, current, run, at(10), at(100))
            .unwrap();
        store
            .finish_forwarding(Paperless, document, run, Some(failure))
            .unwrap();
        assert!(pending(&store, Paperless).is_empty(), "{failure}");
    }
}
