//! Conversation history, isolation, duplicate handling and the on-disk boundary.

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use hex_adapters::conversations::SqliteConversationStore;
use hex_application::{
    ChatMessage, ChatRequest, ConversationStore, LedgerError, Role, StorageCause,
};
use hex_domain::{ChatAdapter, ChatId, Conversation, MessageText, MessageTs};
use rusqlite::Connection;
use tempfile::TempDir;

const FILE: &str = "conversations.sqlite";
const SLACK: ChatAdapter = ChatAdapter::new("slack");
const OTHER: ChatAdapter = ChatAdapter::new("other");

fn private_dir() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn request(root: &str, ts: &str, text: &str) -> ChatRequest {
    ChatRequest {
        conversation: Conversation {
            adapter: SLACK,
            workspace: ChatId::parse("T1").unwrap(),
            channel: ChatId::parse("D1").unwrap(),
            root: MessageTs::parse(root).unwrap(),
        },
        ts: MessageTs::parse(ts).unwrap(),
        text: MessageText::parse(text).unwrap(),
    }
}

fn visible(history: &[ChatMessage]) -> Vec<(Role, &str)> {
    history
        .iter()
        .map(|message| (message.role, message.text.as_str()))
        .collect()
}

#[test]
fn reopening_keeps_first_text_root_and_processing_order() {
    let dir = private_dir();
    let root = request("2.1", "2.1", "first <&>\n");
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert_eq!(
            visible(&store.take(&root).unwrap().unwrap()),
            [(Role::User, "first <&>\n")]
        );
        store
            .record_answer(root.id(), &MessageText::parse("answer").unwrap())
            .unwrap();
        let older = request("2.1", "1.1", "second, unanswered");
        store.take(&older).unwrap().unwrap();
    }
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert_eq!(store.take(&request("2.1", "2.1", "edited")).unwrap(), None);
    assert_eq!(store.take(&request("3.1", "2.1", "moved")).unwrap(), None);
    let more = request("2.1", "4.1", "third");
    assert_eq!(
        visible(&store.take(&more).unwrap().unwrap()),
        [
            (Role::User, "first <&>\n"),
            (Role::Assistant, "answer"),
            (Role::User, "second, unanswered"),
            (Role::User, "third"),
        ]
    );
    let moved_to = request("3.1", "3.1", "other root");
    assert_eq!(
        visible(&store.take(&moved_to).unwrap().unwrap()),
        [(Role::User, "other root")]
    );
    assert_eq!(
        fs::metadata(dir.path().join(FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    drop(store);
    let db = Connection::open_with_flags(
        dir.path().join(FILE),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let coordinates: (String, String, String, String) = db
        .query_row(
            "SELECT c.adapter, c.workspace, c.channel, c.root
             FROM messages m JOIN conversations c ON c.id = m.conversation
             WHERE m.id = ?1",
            [root.id().to_bytes()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        coordinates,
        ("slack".into(), "T1".into(), "D1".into(), "2.1".into())
    );
}

#[test]
fn a_frozen_version_one_database_resumes_its_history_and_deduplication() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    // Written by a3a113b7d; never regenerate it. A new schema version adds a fixture and an upgrade.
    fs::write(&path, include_bytes!("fixtures/conversations-v1.sqlite")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();

    let store = SqliteConversationStore::open(dir.path()).unwrap();
    for (root, ts, text) in [
        ("1.1", "1.1", "frozen root question"),
        ("1.1", "1.2", "frozen unanswered reply"),
        ("2.1", "2.1", "frozen separate question"),
    ] {
        for text in [text, "changed text"] {
            assert_eq!(store.take(&request(root, ts, text)).unwrap(), None, "{ts}");
        }
    }

    let next = request("1.1", "1.3", "new reply");
    assert_eq!(
        visible(&store.take(&next).unwrap().unwrap()),
        [
            (Role::User, "frozen root question"),
            (Role::Assistant, "frozen root answer"),
            (Role::User, "frozen unanswered reply"),
            (Role::User, "new reply"),
        ]
    );
}

#[test]
fn equal_timestamps_in_other_channels_workspaces_and_adapters_do_not_share_history() {
    let dir = private_dir();
    let root = request("1.1", "1.1", "private");
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        store.take(&root).unwrap().unwrap();
        store
            .record_answer(root.id(), &MessageText::parse("private answer").unwrap())
            .unwrap();
    }
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    let blank = request("1.1", "1.1", "independent");
    let mut other_channel = blank.clone();
    other_channel.conversation.channel = ChatId::parse("D2").unwrap();
    let mut other_workspace = blank.clone();
    other_workspace.conversation.workspace = ChatId::parse("T2").unwrap();
    let mut other_adapter = blank;
    other_adapter.conversation.adapter = OTHER;
    for separate in [other_channel, other_workspace, other_adapter] {
        assert_eq!(
            visible(&store.take(&separate).unwrap().unwrap()),
            [(Role::User, "independent")]
        );
    }
}

#[test]
fn corrupt_text_or_message_id_refuses_history_without_taking_the_question() {
    for (corruption, repair, column) in [
        ("question = ' '", "question = 'first'", "question text"),
        (
            "question = CAST(X'FF' AS TEXT)",
            "question = 'first'",
            "question text",
        ),
        ("answer = ' '", "answer = NULL", "answer text"),
        ("id = zeroblob(16)", "id = ?1", "message id"),
    ] {
        let dir = private_dir();
        let root = request("1.1", "1.1", "first");
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        store.take(&root).unwrap().unwrap();
        drop(store);
        let path = dir.path().join(FILE);
        let db = Connection::open(&path).unwrap();
        db.execute(&format!("UPDATE messages SET {corruption}"), [])
            .unwrap();
        drop(db);
        let next = request("1.1", "1.2", "next");
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert!(
            matches!(store.take(&next), Err(LedgerError::Corrupt(found)) if found == column),
            "{corruption} should be refused as corrupt {column}"
        );
        drop(store);
        let db = Connection::open(&path).unwrap();
        let bytes = root.id().to_bytes();
        let params: &[&dyn rusqlite::ToSql] = if repair.contains("?1") {
            &[&bytes]
        } else {
            &[]
        };
        db.execute(&format!("UPDATE messages SET {repair}"), params)
            .unwrap();
        drop(db);
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert_eq!(
            visible(&store.take(&next).unwrap().unwrap()),
            [(Role::User, "first"), (Role::User, "next")]
        );
    }
}

#[test]
fn another_schema_version_is_refused_unchanged() {
    let dir = private_dir();
    drop(SqliteConversationStore::open(dir.path()).unwrap());
    let path = dir.path().join(FILE);
    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 42).unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    assert!(matches!(
        SqliteConversationStore::open(dir.path()),
        Err(LedgerError::UnsupportedSchema {
            found: 42,
            expected: 1
        })
    ));
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn a_nonempty_version_zero_database_is_refused_unchanged() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let db = Connection::open(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    db.execute_batch("CREATE TABLE unrelated (id INTEGER); INSERT INTO unrelated VALUES (1);")
        .unwrap();
    drop(db);

    let before = fs::read(&path).unwrap();
    let result = SqliteConversationStore::open(dir.path());
    assert!(matches!(
        result,
        Err(LedgerError::UnsupportedSchema {
            found: 0,
            expected: 1
        })
    ));
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn a_version_zero_database_with_only_an_application_id_is_refused_unchanged() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let db = Connection::open(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    db.pragma_update(None, "application_id", 1234).unwrap();
    drop(db);

    let before = fs::read(&path).unwrap();
    let error = SqliteConversationStore::open(dir.path()).err().unwrap();
    assert_eq!(
        error.to_string(),
        "stored schema version 0 is not supported (this build reads 1)"
    );
    assert!(
        fs::read(path).unwrap() == before,
        "Conversation file changed"
    );
}

#[test]
fn a_preexisting_empty_state_file_accepts_a_question() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    fs::write(&path, b"").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();

    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert_eq!(
        visible(
            &store
                .take(&request("1.1", "1.1", "first"))
                .unwrap()
                .unwrap()
        ),
        [(Role::User, "first")]
    );
}

fn assert_foreign_schema_is_refused(dir: &TempDir, sql: &str) {
    let path = dir.path().join(FILE);
    let db = Connection::open(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    db.execute_batch(sql).unwrap();
    drop(db);

    let before = fs::read(&path).unwrap();
    let refused = SqliteConversationStore::open(dir.path());
    assert!(
        matches!(refused, Err(LedgerError::Corrupt("conversation schema"))),
        "expected conversation schema error, got {:?}",
        refused.err()
    );
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn a_foreign_version_one_database_is_refused_unchanged() {
    assert_foreign_schema_is_refused(
        &private_dir(),
        "CREATE TABLE unrelated (id INTEGER); PRAGMA user_version = 1;",
    );
}

#[test]
fn a_version_one_database_with_a_question_skipping_trigger_is_refused_unchanged() {
    let dir = private_dir();
    drop(SqliteConversationStore::open(dir.path()).unwrap());
    assert_foreign_schema_is_refused(
        &dir,
        "CREATE TRIGGER skipped BEFORE INSERT ON messages BEGIN SELECT RAISE(IGNORE); END;",
    );
}

#[test]
fn a_version_one_database_without_a_unique_message_id_is_refused_unchanged() {
    let dir = private_dir();
    drop(SqliteConversationStore::open(dir.path()).unwrap());
    assert_foreign_schema_is_refused(
        &dir,
        "DROP TABLE messages;
         CREATE TABLE messages (
             position INTEGER PRIMARY KEY,
             id BLOB NOT NULL CHECK (length(id) = 16),
             conversation BLOB NOT NULL REFERENCES conversations (id),
             question TEXT NOT NULL,
             answer TEXT
         ) STRICT;
         CREATE INDEX messages_by_conversation ON messages (conversation);",
    );
}

fn assert_refusal_preserves_uncheckpointed_wal(version: i64) {
    let source = private_dir();
    let db = Connection::open(source.path().join(FILE)).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE unrelated (id INTEGER);
         INSERT INTO unrelated VALUES (1);",
    )
    .unwrap();
    db.pragma_update(None, "user_version", version).unwrap();

    // Copy before the last writer closes so committed changes are still in the WAL.
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let wal_name = format!("{FILE}-wal");
    let wal = dir.path().join(&wal_name);
    let before = fs::read(source.path().join(FILE)).unwrap();
    let wal_before = fs::read(source.path().join(wal_name)).unwrap();
    fs::write(&path, &before).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&wal, &wal_before).unwrap();
    drop(db);

    let refused = SqliteConversationStore::open(dir.path());
    assert!(
        matches!(
            (version, &refused),
            (1, Err(LedgerError::Corrupt("conversation schema")))
                | (
                    42,
                    Err(LedgerError::UnsupportedSchema {
                        found: 42,
                        expected: 1
                    })
                )
        ),
        "unexpected refusal: {:?}",
        refused.err()
    );
    assert!(wal.exists(), "refusal removed the WAL");
    assert!(
        fs::read(wal).unwrap() == wal_before,
        "refusal changed the WAL"
    );
    assert!(
        fs::read(path).unwrap() == before,
        "refusal changed the database"
    );
}

#[test]
fn another_version_is_refused_without_checkpointing_its_wal() {
    assert_refusal_preserves_uncheckpointed_wal(42);
}

#[test]
fn a_foreign_version_one_database_is_refused_without_checkpointing_its_wal() {
    assert_refusal_preserves_uncheckpointed_wal(1);
}

#[test]
fn a_fifo_at_the_state_file_is_refused_without_blocking() {
    let dir = private_dir();
    let path = dir.path().join(FILE);
    let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: name is a live NUL-terminated path in the test's private directory.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let open = || {
        let (send, receive) = mpsc::channel();
        let state = dir.path().to_path_buf();
        thread::spawn(move || {
            let _ = send.send(SqliteConversationStore::open(&state));
        });
        receive
            .recv_timeout(Duration::from_secs(2))
            .expect("opening a FIFO must not block")
    };
    let assert_refused = || {
        let refusal = open().err();
        assert!(
            matches!(
                refusal,
                Some(LedgerError::Storage {
                    during: "use the state file (it must be a regular file that you own and can write)",
                    cause: StorageCause::CannotOpen,
                })
            ),
            "{refusal:?}"
        );
    };
    assert_refused();

    // A FIFO with a reader is still refused.
    let _reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)
        .unwrap();
    assert_refused();
}

#[test]
fn only_a_taken_unanswered_message_accepts_an_answer() {
    let dir = private_dir();
    let root = request("1.1", "1.1", "question");
    let next = request("1.1", "1.2", "next");
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    let first = MessageText::parse("first answer").unwrap();
    let other = MessageText::parse("not recorded").unwrap();

    let not_taken = store.record_answer(next.id(), &other);
    store.take(&root).unwrap().unwrap();
    store.record_answer(root.id(), &first).unwrap();
    let already_answered = store.record_answer(root.id(), &other);

    assert!(matches!(not_taken, Err(LedgerError::Corrupt(_))));
    assert!(matches!(already_answered, Err(LedgerError::Corrupt(_))));
    drop(store);
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert_eq!(
        visible(&store.take(&next).unwrap().unwrap()),
        [
            (Role::User, "question"),
            (Role::Assistant, "first answer"),
            (Role::User, "next"),
        ]
    );
}

#[test]
fn only_one_store_can_hold_the_state_until_it_closes() {
    const CHILD_STATE: &str = "HEX_TEST_CONVERSATION_LOCK_STATE";
    const REFUSED: &str = "child observed LedgerError::InUse";
    if let Some(state) = std::env::var_os(CHILD_STATE) {
        let refusal = SqliteConversationStore::open(state.as_ref()).err();
        assert!(matches!(refusal, Some(LedgerError::InUse)), "{refusal:?}");
        println!("{REFUSED}");
        return;
    }

    let dir = private_dir();
    let assert_child_refused = |phase| {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "only_one_store_can_hold_the_state_until_it_closes",
                "--nocapture",
            ])
            .env(CHILD_STATE, dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("{phase}: child timed out");
            }
            thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.lines().any(|line| line == REFUSED),
            "{phase}: {stdout}\n{stderr}"
        );
    };

    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert_child_refused("before second open");
    assert!(matches!(
        SqliteConversationStore::open(dir.path()),
        Err(LedgerError::InUse)
    ));
    assert_child_refused("after second open");
    drop(store);
    SqliteConversationStore::open(dir.path()).unwrap();
}

#[test]
fn an_insecure_state_directory_is_refused_without_creating_a_file() {
    let dir = private_dir();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750)).unwrap();
    assert!(matches!(
        SqliteConversationStore::open(dir.path()),
        Err(LedgerError::Storage {
            cause: StorageCause::PermissionDenied,
            ..
        })
    ));
    assert!(!dir.path().join(FILE).exists());
}

#[test]
fn a_state_file_with_group_access_is_refused() {
    let dir = private_dir();
    drop(SqliteConversationStore::open(dir.path()).unwrap());
    fs::set_permissions(dir.path().join(FILE), fs::Permissions::from_mode(0o640)).unwrap();
    assert!(matches!(
        SqliteConversationStore::open(dir.path()),
        Err(LedgerError::Storage {
            cause: StorageCause::PermissionDenied,
            ..
        })
    ));
}
