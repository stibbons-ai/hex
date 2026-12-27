//! Intake store contract: an outcome per delivery, committed atomically with its event,
//! readable after reopening, never replaced, and only in a private directory.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use hex_adapters::intake::{FILE, SqliteIntakeStore, StoredFailure, StoredIntake};
use hex_application::{IntakeStore, LedgerError, Recorded};
use hex_domain::{
    AcceptanceFailed, Category, EventId, IntakeAccepted, IntakeId, MailDelivery, MailSource,
    OccurredAt, Refusal, RunId, Uid, UidValidity,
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
        "cannot use the state directory (it must be yours, mode 700): cannot open"
    );
    assert_eq!(fs::read(&target).unwrap(), b"");
    assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&real).unwrap().count(), 1);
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
fn another_schema_version_is_refused_unchanged() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA user_version = 9")
        .unwrap();
    assert!(matches!(
        SqliteIntakeStore::open(dir.path()),
        Err(LedgerError::UnsupportedSchema {
            found: 9,
            expected: 1
        })
    ));
}
