//! Conversation history, isolation, duplicate handling and the on-disk boundary.

use std::fs;
use std::os::unix::fs::PermissionsExt;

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
        assert!(matches!(store.take(&next), Err(LedgerError::Corrupt(found)) if found == column));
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
