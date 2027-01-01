//! Conversation history, isolation, duplicate handling and the on-disk boundary.

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use hex_adapters::conversations::{AcceptError, SqliteConversationStore};
use hex_application::{
    ChatMessage, ChatProgress, ChatRequest, ChatState, ClaimedMessage, Continuation,
    ConversationStore, LedgerError, ModelTurn, ProviderCallId, RecordedCall, StorageCause,
    ToolCall, ToolCalls, ToolOutcome, Turn, UNRECORDED_OUTCOME,
};
use hex_domain::{ChatAdapter, ChatId, Conversation, ConversationId, MessageText, MessageTs};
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

fn visible(history: &[ChatMessage]) -> Vec<(&str, &str)> {
    history
        .iter()
        .map(|message| match message {
            ChatMessage::Question(text) => ("user", text.as_str()),
            ChatMessage::Turn(Turn::Answer { text, .. }) => ("assistant", text.as_str()),
            _ => panic!("expected a text exchange"),
        })
        .collect()
}

fn answer(text: &str) -> ModelTurn {
    Turn::Answer {
        text: MessageText::parse(text).unwrap(),
        continuation: None,
    }
}

fn claim(
    store: &SqliteConversationStore,
    conversation: &Conversation,
    busy: &[ConversationId],
) -> Option<ClaimedMessage> {
    store
        .claim(
            conversation.adapter,
            &conversation.workspace,
            &conversation.channel,
            busy,
        )
        .unwrap()
}

fn frozen_v1(dir: &TempDir) {
    let path = dir.path().join(FILE);
    // Written by a3a113b7d; never regenerate it.
    fs::write(&path, include_bytes!("fixtures/conversations-v1.sqlite")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn damaged_oldest_conversation_does_not_hide_healthy_work() {
    for edit in [
        "UPDATE conversations SET root = 'bad' WHERE root = '1.1'",
        "UPDATE conversations SET root = '3.1' WHERE root = '1.1'",
        "UPDATE conversations SET channel = 'D2' WHERE root = '1.1'",
        "UPDATE conversations SET adapter = 'other' WHERE root = '1.1'",
        "UPDATE conversations SET workspace = 'T2' WHERE root = '1.1'",
    ] {
        let dir = private_dir();
        let first = request("1.1", "1.1", "damaged");
        let later = request("1.1", "1.2", "blocked");
        let new_reply = request("1.1", "1.3", "refused");
        let healthy = request("2.1", "2.1", "healthy");
        {
            let store = SqliteConversationStore::open(dir.path()).unwrap();
            for question in [&first, &later, &healthy] {
                assert!(store.accept(question).unwrap());
            }
        }
        let path = dir.path().join(FILE);
        Connection::open(&path).unwrap().execute(edit, []).unwrap();
        let before = fs::read(&path).unwrap();
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        let admitted = store.accept(&new_reply);
        assert!(
            matches!(
                admitted,
                Err(AcceptError::Failed(LedgerError::Corrupt("conversation id")))
            ),
            "{edit}: {admitted:?}"
        );
        assert_eq!(
            claim(&store, &healthy.conversation, &[]).unwrap().id,
            healthy.id()
        );
        let busy = ConversationId::derive(&healthy.conversation);
        assert!(claim(&store, &healthy.conversation, &[busy]).is_none());
        drop(store);
        assert_eq!(fs::read(path).unwrap(), before);
    }
}

fn delete_parent(dir: &TempDir) {
    let db = Connection::open(dir.path().join(FILE)).unwrap();
    db.pragma_update(None, "foreign_keys", false).unwrap();
    assert_eq!(
        db.execute("DELETE FROM conversations WHERE root = '1.1'", [])
            .unwrap(),
        1
    );
}

fn reinsert_parent(dir: &TempDir, conversation: &Conversation) {
    Connection::open(dir.path().join(FILE))
        .unwrap()
        .execute(
            "INSERT INTO conversations (id, adapter, workspace, channel, root)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                ConversationId::derive(conversation).to_bytes(),
                conversation.adapter.as_str(),
                conversation.workspace.as_str(),
                conversation.channel.as_str(),
                conversation.root.as_str(),
            ),
        )
        .unwrap();
}

#[test]
fn a_missing_parent_is_not_recreated_and_pending_work_resumes_after_repair() {
    let dir = private_dir();
    let first = request("1.1", "1.1", "orphan");
    let later = request("1.1", "1.2", "later");
    let healthy = request("2.1", "2.1", "healthy");
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert!(store.accept(&first).unwrap());
        assert!(store.accept(&healthy).unwrap());
    }
    delete_parent(&dir);
    let path = dir.path().join(FILE);
    let before = fs::read(&path).unwrap();
    for _ in 0..2 {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert_eq!(
            claim(&store, &healthy.conversation, &[]).unwrap().id,
            healthy.id()
        );
        assert!(!store.accept(&first).unwrap());
        let admitted = store.accept(&later);
        assert!(
            matches!(
                admitted,
                Err(AcceptError::Failed(LedgerError::Corrupt(
                    "missing conversation"
                )))
            ),
            "{admitted:?}"
        );
        drop(store);
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    reinsert_parent(&dir, &first.conversation);
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert!(store.accept(&later).unwrap());
    assert_eq!(
        claim(&store, &first.conversation, &[]).unwrap().id,
        first.id()
    );
    store
        .record_turn(first.id(), 0, &answer("repaired"))
        .unwrap();
    store.close(first.id()).unwrap();
    let busy = ConversationId::derive(&healthy.conversation);
    assert_eq!(
        claim(&store, &later.conversation, &[busy]).unwrap().id,
        later.id()
    );
}

#[test]
fn a_missing_parent_with_only_closed_messages_is_not_recreated() {
    let dir = private_dir();
    let first = request("1.1", "1.1", "closed orphan");
    let later = request("1.1", "1.2", "later");
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert!(store.accept(&first).unwrap());
        store.record_turn(first.id(), 0, &answer("done")).unwrap();
        store.close(first.id()).unwrap();
    }
    delete_parent(&dir);
    let path = dir.path().join(FILE);
    let before = fs::read(&path).unwrap();
    for _ in 0..2 {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        let admitted = store.accept(&later);
        assert!(
            matches!(
                admitted,
                Err(AcceptError::Failed(LedgerError::Corrupt(
                    "missing conversation"
                )))
            ),
            "{admitted:?}"
        );
        drop(store);
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    reinsert_parent(&dir, &first.conversation);
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert!(store.accept(&later).unwrap());
    assert_eq!(
        claim(&store, &later.conversation, &[]).unwrap().id,
        later.id()
    );
    assert_eq!(
        visible(&store.history(later.id()).unwrap()),
        [
            ("user", "closed orphan"),
            ("assistant", "done"),
            ("user", "later")
        ]
    );
}

fn move_conversation_key(db: &Connection, from: [u8; 16], to: [u8; 16]) {
    assert_eq!(
        db.execute("UPDATE conversations SET id = ?1 WHERE id = ?2", (to, from))
            .unwrap(),
        1
    );
    db.execute(
        "UPDATE messages SET conversation = ?1 WHERE conversation = ?2",
        (to, from),
    )
    .unwrap();
}

fn conversation_rows(db: &Connection, keys: ([u8; 16], [u8; 16])) -> (String, String) {
    db.query_row(
        "SELECT
            (SELECT json_group_array(json_array(hex(id), adapter, workspace, channel, root)
                                     ORDER BY id)
             FROM conversations WHERE id IN (?1, ?2)),
            (SELECT json_group_array(json_array(position, hex(id), hex(conversation),
                                               question, state, attempts, failed)
                                     ORDER BY position)
             FROM messages WHERE conversation IN (?1, ?2))",
        keys,
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

#[test]
fn swapped_conversation_keys_refuse_new_questions_until_repaired() {
    let dir = private_dir();
    let first = request("1.1", "1.1", "first");
    let second = request("2.1", "2.1", "second");
    let first_reply = request("1.1", "1.2", "first reply");
    let second_reply = request("2.1", "2.2", "second reply");
    let healthy = request("3.1", "3.1", "healthy");
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        for question in [&first, &second, &healthy] {
            assert!(store.accept(question).unwrap());
        }
    }

    let db = Connection::open(dir.path().join(FILE)).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    let first_key = ConversationId::derive(&first.conversation).to_bytes();
    let second_key = ConversationId::derive(&second.conversation).to_bytes();
    let swap_keys = || {
        let tx = db.unchecked_transaction().unwrap();
        tx.pragma_update(None, "defer_foreign_keys", true).unwrap();
        move_conversation_key(&tx, first_key, [0; 16]);
        move_conversation_key(&tx, second_key, first_key);
        move_conversation_key(&tx, [0; 16], second_key);
        tx.commit().unwrap();
    };
    swap_keys();
    let before = conversation_rows(&db, (first_key, second_key));
    for ts in ["3.2", "3.3"] {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        for reply in [&first_reply, &second_reply] {
            let admitted = store.accept(reply);
            assert!(
                matches!(
                    admitted,
                    Err(AcceptError::Failed(LedgerError::Corrupt("conversation id")))
                ),
                "reply {}: {admitted:?}",
                reply.ts.as_str()
            );
        }
        for question in [&first, &second] {
            assert!(!store.accept(question).unwrap());
        }
        assert_eq!(
            claim(&store, &healthy.conversation, &[]).unwrap().id,
            healthy.id()
        );
        assert!(store.accept(&request("3.1", ts, "healthy reply")).unwrap());
        drop(store);
        assert_eq!(conversation_rows(&db, (first_key, second_key)), before);
    }

    swap_keys();
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert!(store.accept(&first_reply).unwrap());
    assert!(store.accept(&second_reply).unwrap());
    let busy = [ConversationId::derive(&healthy.conversation)];
    for question in [&first, &second] {
        assert_eq!(
            claim(&store, &question.conversation, &busy).unwrap().id,
            question.id()
        );
        store
            .record_turn(question.id(), 0, &answer("done"))
            .unwrap();
        store.close(question.id()).unwrap();
    }
    for (question, reply) in [(&first, &first_reply), (&second, &second_reply)] {
        assert_eq!(
            claim(&store, &reply.conversation, &busy).unwrap().id,
            reply.id()
        );
        assert_eq!(
            visible(&store.history(reply.id()).unwrap()),
            [
                ("user", question.text.as_str()),
                ("assistant", "done"),
                ("user", reply.text.as_str()),
            ]
        );
        store.record_turn(reply.id(), 0, &answer("done")).unwrap();
        store.close(reply.id()).unwrap();
    }
}

#[test]
fn a_wrong_conversation_key_refuses_new_questions_until_repaired() {
    for closed in [false, true] {
        let dir = private_dir();
        let first = request("1.1", "1.1", "first");
        let second = request("1.1", "1.2", "second");
        let third = request("1.1", "1.3", "third");
        let healthy = request("2.1", "2.1", "healthy");
        {
            let store = SqliteConversationStore::open(dir.path()).unwrap();
            for question in [&first, &second, &healthy] {
                assert!(store.accept(question).unwrap());
            }
            if closed {
                for question in [&first, &second] {
                    store
                        .record_turn(question.id(), 0, &answer("done"))
                        .unwrap();
                    store.close(question.id()).unwrap();
                }
            }
        }
        let db = Connection::open(dir.path().join(FILE)).unwrap();
        db.pragma_update(None, "foreign_keys", true).unwrap();
        let move_key = |from, to| {
            let tx = db.unchecked_transaction().unwrap();
            tx.pragma_update(None, "defer_foreign_keys", true).unwrap();
            move_conversation_key(&tx, from, to);
            tx.commit().unwrap();
        };
        let key = ConversationId::derive(&first.conversation).to_bytes();
        move_key(key, [0; 16]);
        let rows = || conversation_rows(&db, (key, [0; 16]));
        let before = rows();
        for ts in ["2.2", "2.3"] {
            let store = SqliteConversationStore::open(dir.path()).unwrap();
            let admitted = store.accept(&third);
            assert!(
                matches!(
                    admitted,
                    Err(AcceptError::Failed(LedgerError::Corrupt("conversation id")))
                ),
                "closed={closed}: {admitted:?}"
            );
            assert!(!store.accept(&first).unwrap());
            assert_eq!(
                claim(&store, &healthy.conversation, &[]).unwrap().id,
                healthy.id()
            );
            assert!(store.accept(&request("2.1", ts, "healthy reply")).unwrap());
            drop(store);
            assert_eq!(rows(), before);
        }

        move_key([0; 16], key);
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert!(store.accept(&third).unwrap());
        let busy = [ConversationId::derive(&healthy.conversation)];
        if !closed {
            for question in [&first, &second] {
                assert_eq!(
                    claim(&store, &question.conversation, &busy).unwrap().id,
                    question.id()
                );
                store
                    .record_turn(question.id(), 0, &answer("done"))
                    .unwrap();
                store.close(question.id()).unwrap();
            }
        }
        assert_eq!(
            claim(&store, &third.conversation, &busy).unwrap().id,
            third.id()
        );
        assert_eq!(
            visible(&store.history(third.id()).unwrap()),
            [
                ("user", "first"),
                ("assistant", "done"),
                ("user", "second"),
                ("assistant", "done"),
                ("user", "third"),
            ]
        );
    }
}

#[test]
fn an_edited_root_does_not_block_the_correctly_keyed_conversation() {
    let dir = private_dir();
    let first = request("1.1", "1.1", "healthy");
    let other = request("2.1", "2.1", "damaged");
    let next = request("1.1", "1.2", "healthy reply");
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert!(store.accept(&first).unwrap());
        store.record_turn(first.id(), 0, &answer("done")).unwrap();
        store.close(first.id()).unwrap();
        assert!(store.accept(&other).unwrap());
    }
    Connection::open(dir.path().join(FILE))
        .unwrap()
        .execute(
            "UPDATE conversations SET root = '1.1' WHERE root = '2.1'",
            [],
        )
        .unwrap();
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert!(store.accept(&next).unwrap());
    assert_eq!(
        claim(&store, &next.conversation, &[]).unwrap().id,
        next.id()
    );
}

#[test]
fn reopening_keeps_first_text_root_and_processing_order() {
    let dir = private_dir();
    let root = request("2.1", "2.1", "first <&>\n");
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert!(store.accept(&root).unwrap());
        assert_eq!(
            visible(&store.history(root.id()).unwrap()),
            [("user", "first <&>\n")]
        );
        store.record_turn(root.id(), 0, &answer("answer")).unwrap();
        store.close(root.id()).unwrap();
        let older = request("2.1", "1.1", "second, unanswered");
        assert!(store.accept(&older).unwrap());
    }
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert!(!store.accept(&request("2.1", "2.1", "edited")).unwrap());
    assert!(!store.accept(&request("3.1", "2.1", "moved")).unwrap());
    let more = request("2.1", "4.1", "third");
    assert!(store.accept(&more).unwrap());
    assert_eq!(
        visible(&store.history(more.id()).unwrap()),
        [
            ("user", "first <&>\n"),
            ("assistant", "answer"),
            ("user", "second, unanswered"),
            ("user", "third"),
        ]
    );
    let moved_to = request("3.1", "3.1", "other root");
    assert!(store.accept(&moved_to).unwrap());
    assert_eq!(
        visible(&store.history(moved_to.id()).unwrap()),
        [("user", "other root")]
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
    frozen_v1(&dir);
    drop(SqliteConversationStore::open(dir.path()).unwrap());
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert_eq!(
        claim(&store, &request("1.1", "1.1", "ignored").conversation, &[]),
        None
    );
    for (root, ts, text) in [
        ("1.1", "1.1", "frozen root question"),
        ("1.1", "1.2", "frozen unanswered reply"),
        ("2.1", "2.1", "frozen separate question"),
    ] {
        for text in [text, "changed text"] {
            assert!(!store.accept(&request(root, ts, text)).unwrap(), "{ts}");
        }
    }

    let next = request("1.1", "1.3", "new reply");
    assert!(store.accept(&next).unwrap());
    assert_eq!(
        claim(&store, &next.conversation, &[]).unwrap().id,
        next.id()
    );
    assert_eq!(
        visible(&store.history(next.id()).unwrap()),
        [
            ("user", "frozen root question"),
            ("assistant", "frozen root answer"),
            ("user", "frozen unanswered reply"),
            ("user", "new reply"),
        ]
    );
}

#[test]
fn equal_timestamps_in_other_channels_workspaces_and_adapters_do_not_share_history() {
    let dir = private_dir();
    let root = request("1.1", "1.1", "private");
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        store.accept(&root).unwrap();
        store
            .record_turn(root.id(), 0, &answer("private answer"))
            .unwrap();
        store.close(root.id()).unwrap();
    }
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    let blank = request("1.1", "1.1", "independent");
    let mut other_channel = blank.clone();
    other_channel.conversation.channel = ChatId::parse("D2").unwrap();
    let mut other_workspace = blank.clone();
    other_workspace.conversation.workspace = ChatId::parse("T2").unwrap();
    let mut other_adapter = blank;
    other_adapter.conversation.adapter = OTHER;
    assert_eq!(claim(&store, &root.conversation, &[]), None);
    for separate in [&other_channel, &other_workspace, &other_adapter] {
        assert!(store.accept(separate).unwrap());
    }
    assert_eq!(claim(&store, &root.conversation, &[]), None);
    for separate in [other_channel, other_workspace, other_adapter] {
        assert_eq!(
            claim(&store, &separate.conversation, &[]).unwrap().id,
            separate.id()
        );
        assert_eq!(
            visible(&store.history(separate.id()).unwrap()),
            [("user", "independent")]
        );
    }
}

#[test]
fn corrupt_text_or_message_id_refuses_model_history() {
    for (corruption, column) in [
        ("UPDATE messages SET question = ' '", "question text"),
        (
            "UPDATE messages SET question = CAST(X'FF' AS TEXT)",
            "question text",
        ),
        ("UPDATE turns SET text = ' '", "answer text"),
        (
            "UPDATE messages SET id = zeroblob(16) WHERE position = 1",
            "message id",
        ),
    ] {
        let dir = private_dir();
        let root = request("1.1", "1.1", "first");
        let next = request("1.1", "1.2", "next");
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        store.accept(&root).unwrap();
        store.record_turn(root.id(), 0, &answer("answer")).unwrap();
        store.close(root.id()).unwrap();
        store.accept(&next).unwrap();
        drop(store);
        let db = Connection::open(dir.path().join(FILE)).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        db.execute(corruption, []).unwrap();
        drop(db);
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert!(
            matches!(store.history(next.id()), Err(LedgerError::Corrupt(found)) if found == column),
            "{corruption} should be refused as corrupt {column}"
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
            expected: 2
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
            expected: 2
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
        "stored schema version 0 is not supported (this build reads 2)"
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
    let first = request("1.1", "1.1", "first");
    assert!(store.accept(&first).unwrap());
    assert_eq!(
        visible(&store.history(first.id()).unwrap()),
        [("user", "first")]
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
    frozen_v1(&dir);
    assert_foreign_schema_is_refused(
        &dir,
        "CREATE TRIGGER skipped BEFORE INSERT ON messages BEGIN SELECT RAISE(IGNORE); END;",
    );
}

#[test]
fn a_version_one_database_without_a_unique_message_id_is_refused_unchanged() {
    let dir = private_dir();
    frozen_v1(&dir);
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

fn assert_refusal_preserves_uncheckpointed_wal(version: i64, v2_change: Option<&str>) {
    let source = private_dir();
    if v2_change.is_some() {
        drop(SqliteConversationStore::open(source.path()).unwrap());
    }
    let db = Connection::open(source.path().join(FILE)).unwrap();
    db.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
    db.execute_batch(
        v2_change
            .unwrap_or("CREATE TABLE unrelated (id INTEGER); INSERT INTO unrelated VALUES (1);"),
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
            (1 | 2, Err(LedgerError::Corrupt("conversation schema")))
                | (
                    42,
                    Err(LedgerError::UnsupportedSchema {
                        found: 42,
                        expected: 2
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
    assert_refusal_preserves_uncheckpointed_wal(42, None);
}

#[test]
fn a_foreign_version_one_database_is_refused_without_checkpointing_its_wal() {
    assert_refusal_preserves_uncheckpointed_wal(1, None);
}

#[test]
fn a_foreign_version_two_database_is_refused_without_checkpointing_its_wal() {
    assert_refusal_preserves_uncheckpointed_wal(2, None);
}

#[test]
fn a_nearly_valid_version_two_schema_is_refused_without_changing_database_or_wal() {
    assert_refusal_preserves_uncheckpointed_wal(
        2,
        Some("CREATE TRIGGER skipped BEFORE INSERT ON messages BEGIN SELECT RAISE(IGNORE); END;"),
    );
    assert_refusal_preserves_uncheckpointed_wal(2, Some(
        "PRAGMA foreign_keys = OFF;
         DROP TABLE messages;
         CREATE TABLE messages (
             position INTEGER PRIMARY KEY,
             id BLOB NOT NULL CHECK (length(id) = 16),
             conversation BLOB NOT NULL REFERENCES conversations (id),
             question TEXT NOT NULL,
             state TEXT NOT NULL DEFAULT 'working' CHECK (state IN ('working', 'replying', 'closed')),
             attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 4),
             failed INTEGER NOT NULL DEFAULT 0 CHECK (failed IN (0, 1)),
             CHECK (state != 'working' OR failed = 0)
         ) STRICT;
         CREATE INDEX messages_by_conversation ON messages (conversation, position);
         CREATE INDEX open_messages_by_conversation ON messages (conversation, position) WHERE state != 'closed';"
    ));
}

#[test]
fn an_upgrade_copy_failure_rolls_back_schema_version_and_history() {
    let dir = private_dir();
    frozen_v1(&dir);
    let path = dir.path().join(FILE);
    let orphan = request("99.1", "99.1", "orphan");
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        db.execute(
            "INSERT INTO messages(id, conversation, question) VALUES (?1, ?2, 'orphan')",
            (
                orphan.id().to_bytes(),
                ConversationId::derive(&orphan.conversation).to_bytes(),
            ),
        )
        .unwrap();
    }
    let before = fs::read(&path).unwrap();
    assert!(matches!(
        SqliteConversationStore::open(dir.path()),
        Err(LedgerError::Storage {
            during: "upgrade the conversation schema",
            ..
        })
    ));
    assert_eq!(fs::read(&path).unwrap(), before);
    let db = Connection::open(&path).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row(
            "SELECT answer FROM messages WHERE question = 'frozen root question'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "frozen root answer"
    );
    db.execute(
        "DELETE FROM messages WHERE id = ?1",
        [orphan.id().to_bytes()],
    )
    .unwrap();
    drop(db);
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert_eq!(
        visible(&store.history(request("1.1", "1.1", "unused").id()).unwrap()),
        [
            ("user", "frozen root question"),
            ("assistant", "frozen root answer")
        ]
    );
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
fn only_an_accepted_working_message_accepts_an_answer() {
    let dir = private_dir();
    let root = request("1.1", "1.1", "question");
    let next = request("1.1", "1.2", "next");
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert!(matches!(
        store.record_turn(next.id(), 0, &answer("unrecorded")),
        Err(LedgerError::Corrupt(_))
    ));
    assert!(store.accept(&root).unwrap());
    store
        .record_turn(root.id(), 0, &answer("first answer"))
        .unwrap();
    assert!(matches!(
        store.record_turn(root.id(), 1, &answer("unrecorded")),
        Err(LedgerError::Corrupt(_))
    ));
    drop(store);
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert!(store.accept(&next).unwrap());
    assert_eq!(
        visible(&store.history(next.id()).unwrap()),
        [
            ("user", "question"),
            ("assistant", "first answer"),
            ("user", "next"),
        ]
    );
}

#[test]
fn claim_skips_busy_conversations_and_history_excludes_later_messages() {
    let dir = private_dir();
    let first = request("1.1", "1.1", "first");
    let second = request("1.1", "1.2", "second");
    let other = request("2.1", "2.1", "other");
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    for request in [&first, &second, &other] {
        assert!(store.accept(request).unwrap());
    }
    let busy = ConversationId::derive(&first.conversation);
    assert_eq!(
        claim(&store, &first.conversation, &[]).unwrap().id,
        first.id()
    );
    assert_eq!(
        claim(&store, &first.conversation, &[busy]).unwrap().id,
        other.id()
    );
    assert_eq!(
        visible(&store.history(first.id()).unwrap()),
        [("user", "first")]
    );
    store.record_failure(first.id()).unwrap();
    store.close(first.id()).unwrap();
    assert_eq!(
        claim(&store, &first.conversation, &[]).unwrap().id,
        second.id()
    );
}

#[test]
fn checkpoints_round_trip_and_terminal_failure_completes_only_pending_calls() {
    let dir = private_dir();
    let first = request("1.1", "1.1", "first");
    let continuation = Continuation {
        format: "anthropic:m".into(),
        data: r#"[{"type":"thinking","signature":"sample"}]"#.into(),
    };
    let calls = [
        ToolCall {
            provider_id: ProviderCallId::parse("one").unwrap(),
            name: "test".into(),
            arguments: r#"{"c":1}"#.into(),
        },
        ToolCall {
            provider_id: ProviderCallId::parse("two").unwrap(),
            name: "test".into(),
            arguments: r#"{"c":2}"#.into(),
        },
    ];
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert!(store.accept(&first).unwrap());
        store
            .record_turn(
                first.id(),
                0,
                &Turn::Tools {
                    text: Some(MessageText::parse("before tools").unwrap()),
                    calls: ToolCalls::new(calls.to_vec()).unwrap(),
                    continuation: Some(continuation.clone()),
                },
            )
            .unwrap();
        let ChatState::Working {
            turns: 1,
            pending: Some(pending),
        } = store.load(first.id()).unwrap().state
        else {
            panic!("expected the first pending call");
        };
        assert_eq!(
            (pending.turn, pending.position, &pending.call),
            (0, 0, &calls[0])
        );
        store
            .record_outcome(first.id(), 0, 0, &ToolOutcome::Succeeded("effect".into()))
            .unwrap();
        for previous in 0..4 {
            store.count_attempt(first.id(), previous).unwrap();
        }
    }
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    let progress = store.load(first.id()).unwrap();
    assert_eq!(progress.attempts, 4);
    assert!(matches!(
        store.count_attempt(first.id(), 4),
        Err(LedgerError::Corrupt(_))
    ));
    assert!(matches!(
        store.count_attempt(first.id(), 0),
        Err(LedgerError::Corrupt(_))
    ));
    assert_eq!(store.load(first.id()).unwrap().attempts, 4);
    let ChatState::Working {
        turns: 1,
        pending: Some(pending),
    } = progress.state
    else {
        panic!("expected one turn with a pending call")
    };
    assert_eq!(
        (pending.turn, pending.position, &pending.call),
        (0, 1, &calls[1])
    );
    let history = store.history(first.id()).unwrap();
    let [
        ChatMessage::Question(_),
        ChatMessage::Turn(Turn::Tools {
            text,
            calls: recorded,
            continuation: opaque,
        }),
    ] = history.as_slice()
    else {
        panic!("expected tools")
    };
    assert_eq!(text.as_ref().unwrap().as_str(), "before tools");
    assert_eq!(*opaque, Some(continuation));
    assert_eq!(recorded.as_slice()[0].call, calls[0]);
    assert_eq!(recorded.as_slice()[1].call, calls[1]);
    assert_eq!(
        recorded.as_slice()[0].outcome,
        Some(ToolOutcome::Succeeded("effect".into()))
    );
    assert_eq!(recorded.as_slice()[1].outcome, None);
    assert!(matches!(
        store.record_outcome(first.id(), 0, 0, &ToolOutcome::Failed("late".into())),
        Err(LedgerError::Corrupt(_))
    ));
    assert_eq!(store.record_failure(first.id()).unwrap(), 0);
    assert_eq!(
        store.load(first.id()).unwrap().state,
        ChatState::Replying(None)
    );
    store.close(first.id()).unwrap();
    let next = request("1.1", "1.2", "next");
    store.accept(&next).unwrap();
    let history = store.history(next.id()).unwrap();
    let [
        ChatMessage::Question(_),
        ChatMessage::Turn(Turn::Tools { calls, .. }),
        ChatMessage::Question(_),
    ] = history.as_slice()
    else {
        panic!("expected completed exchange and no apology")
    };
    assert_eq!(
        calls.as_slice()[0].outcome,
        Some(ToolOutcome::Succeeded("effect".into()))
    );
    assert_eq!(
        calls.as_slice()[1].outcome,
        Some(ToolOutcome::Failed(
            "No result was recorded; the call may or may not have taken effect.".into()
        ))
    );

    let id = next.id();
    store.record_turn(id, 0, &answer("answer")).unwrap();
    for previous in 0..3 {
        store.count_attempt(id, previous).unwrap();
    }
    assert_eq!(store.load(id).unwrap().attempts, 3);
    assert_eq!(store.record_failure(id).unwrap(), 0);
    let assert_apology = |store: &SqliteConversationStore| {
        let progress = store.load(id).unwrap();
        assert_eq!(progress.attempts, 0);
        assert_eq!(progress.state, ChatState::Replying(None));
    };
    assert_apology(&store);
    drop(store);
    assert_apology(&SqliteConversationStore::open(dir.path()).unwrap());
}

#[test]
fn concurrent_conversations_keep_their_own_calls_outcomes_and_attempts_across_reopen() {
    let dir = private_dir();
    let a = request("1.1", "1.1", "first");
    let b = request("2.1", "2.1", "other");
    let open = || SqliteConversationStore::open(dir.path()).unwrap();
    let [a0, a1, a2, b0, b1, b2] = ["a0", "a1", "a2", "b0", "b1", "b2"].map(|key| ToolCall {
        provider_id: ProviderCallId::parse(key).unwrap(),
        name: format!("tool_{key}"),
        arguments: format!(r#"{{"key":"{key}"}}"#),
    });
    let tools = |calls: &[ToolCall]| Turn::Tools {
        text: None,
        calls: ToolCalls::new(calls.to_vec()).unwrap(),
        continuation: None,
    };
    let history_turn = |calls: &[(&ToolCall, Option<ToolOutcome>)]| {
        ChatMessage::Turn(Turn::Tools {
            text: None,
            calls: ToolCalls::new(
                calls
                    .iter()
                    .map(|(call, outcome)| RecordedCall {
                        call: (*call).clone(),
                        outcome: outcome.clone(),
                    })
                    .collect(),
            )
            .unwrap(),
            continuation: None,
        })
    };
    let assert_pending = |state, turns, turn, position, call: &ToolCall| {
        let ChatState::Working {
            turns: recorded_turns,
            pending: Some(pending),
        } = state
        else {
            panic!("expected pending call at ({turn}, {position}), got {state:?}");
        };
        assert_eq!(
            (
                recorded_turns,
                pending.turn,
                pending.position,
                &pending.call
            ),
            (turns, turn, position, call)
        );
    };
    let a_result = ToolOutcome::Succeeded("first result".into());
    let b_result = ToolOutcome::Failed("other result".into());

    let store = open();
    store.accept(&a).unwrap();
    store.accept(&b).unwrap();
    store
        .record_turn(a.id(), 0, &tools(std::slice::from_ref(&a0)))
        .unwrap();
    store
        .record_turn(b.id(), 0, &tools(&[b0.clone(), b1.clone(), b2.clone()]))
        .unwrap();
    store.count_attempt(a.id(), 0).unwrap();
    for previous in 0..3 {
        store.count_attempt(b.id(), previous).unwrap();
    }
    store.record_outcome(a.id(), 0, 0, &a_result).unwrap();
    drop(store);

    let store = open();
    assert_eq!(store.load(a.id()).unwrap().attempts, 0);
    let b_progress = store.load(b.id()).expect("B can resume after A's outcome");
    assert_eq!(
        b_progress.attempts, 3,
        "A's outcome must not reset B's budget"
    );
    assert_pending(b_progress.state, 1, 0, 0, &b0);
    store
        .record_turn(a.id(), 1, &tools(&[a1.clone(), a2.clone()]))
        .unwrap();
    drop(store);

    let store = open();
    let a_progress = store.load(a.id()).expect("A can resume its second turn");
    assert_pending(a_progress.state, 2, 1, 0, &a1);
    let b_progress = store.load(b.id()).expect("B can resume its own turn");
    assert_pending(b_progress.state.clone(), 1, 0, 0, &b0);
    store.record_failure(a.id()).unwrap();
    drop(store);

    let store = open();
    assert_eq!(store.load(a.id()).unwrap().state, ChatState::Replying(None));
    assert_eq!(
        store.load(b.id()).unwrap(),
        b_progress,
        "A's failure must not change B"
    );
    store.record_outcome(b.id(), 0, 0, &b_result).unwrap();
    drop(store);

    let store = open();
    let unrecorded = ToolOutcome::Failed(UNRECORDED_OUTCOME.into());
    assert_eq!(
        store
            .history(a.id())
            .expect("A has separate call lists per turn"),
        [
            ChatMessage::Question(a.text),
            history_turn(&[(&a0, Some(a_result))]),
            history_turn(&[(&a1, Some(unrecorded.clone())), (&a2, Some(unrecorded))]),
        ]
    );
    assert_eq!(
        store.history(b.id()).expect("B has only its own calls"),
        [
            ChatMessage::Question(b.text),
            history_turn(&[(&b0, Some(b_result)), (&b1, None), (&b2, None)]),
        ]
    );
}

#[test]
fn successful_fourth_attempt_resets_the_next_steps_budget_across_reopen() {
    let dir = private_dir();
    let question = request("1.1", "1.1", "first");
    let id = question.id();
    let open = || SqliteConversationStore::open(dir.path()).unwrap();
    let reserve_all = |store: &SqliteConversationStore| {
        for previous in 0..4 {
            store.count_attempt(id, previous).unwrap();
        }
    };
    let store = open();
    store.accept(&question).unwrap();
    reserve_all(&store);
    let turn = Turn::Tools {
        text: None,
        calls: ToolCalls::new(
            ["one", "two"]
                .map(|provider_id| ToolCall {
                    provider_id: ProviderCallId::parse(provider_id).unwrap(),
                    name: "test".into(),
                    arguments: "{}".into(),
                })
                .into(),
        )
        .unwrap(),
        continuation: None,
    };
    store.record_turn(id, 0, &turn).unwrap();
    drop(store);

    for position in 0..2 {
        let store = open();
        let progress = store.load(id).unwrap();
        assert_eq!(progress.attempts, 0, "before call {position}");
        assert!(matches!(progress.state,
            ChatState::Working { turns: 1, pending: Some(call) }
                if (call.turn, call.position) == (0, position)));
        if position == 0 {
            reserve_all(&store);
        }
        store
            .record_outcome(id, 0, position, &ToolOutcome::Succeeded("effect".into()))
            .unwrap();
    }

    let store = open();
    reserve_all(&store);
    store.record_turn(id, 1, &answer("answer")).unwrap();
    drop(store);
    let store = open();
    let progress = store.load(id).unwrap();
    assert_eq!(progress.attempts, 0, "before posting");
    assert_eq!(
        progress.state,
        ChatState::Replying(Some(MessageText::parse("answer").unwrap()))
    );
    store.count_attempt(id, 0).unwrap();
    assert_eq!(store.load(id).unwrap().attempts, 1);
}

#[test]
fn a_failed_call_insert_leaves_no_partially_recorded_turn() {
    let dir = private_dir();
    let question = request("1.1", "1.1", "first");
    let id = question.id();
    let open = || SqliteConversationStore::open(dir.path()).unwrap();
    let store = open();
    store.accept(&question).unwrap();
    store.count_attempt(id, 0).unwrap();
    let turn = |second_id| Turn::Tools {
        text: None,
        calls: ToolCalls::new(
            ["one", second_id]
                .map(|provider_id| ToolCall {
                    provider_id: ProviderCallId::parse(provider_id).unwrap(),
                    name: "test".into(),
                    arguments: "{}".into(),
                })
                .into(),
        )
        .unwrap(),
        continuation: None,
    };
    assert!(matches!(
        store.record_turn(id, 0, &turn("one")),
        Err(LedgerError::Storage {
            during: "record a model turn",
            cause: StorageCause::Constraint,
        })
    ));
    let assert_rolled_back = |store: &SqliteConversationStore| {
        assert_eq!(
            store.load(id).unwrap(),
            ChatProgress {
                attempts: 1,
                state: ChatState::Working {
                    turns: 0,
                    pending: None
                },
            }
        );
        assert_eq!(
            store.history(id).unwrap(),
            [ChatMessage::Question(question.text.clone())]
        );
    };
    assert_rolled_back(&store);
    drop(store);

    let store = open();
    assert_rolled_back(&store);
    store.record_turn(id, 0, &turn("two")).unwrap();
    let progress = store.load(id).unwrap();
    assert_eq!(progress.attempts, 0);
    assert!(matches!(progress.state,
        ChatState::Working { turns: 1, pending: Some(call) }
            if (call.turn, call.position, call.call.provider_id.as_str()) == (0, 0, "one")));
}

#[test]
fn corrupt_claim_progress_and_history_are_refused_without_writes() {
    for (sql, operation, label) in [
        ("UPDATE conversations SET root = 'bad'", "claim", "conversation root"),
        ("UPDATE conversations SET root = '2.1'", "claim", "conversation id"),
        ("UPDATE messages SET state = 'replying'", "load", "answer turn"),
        ("UPDATE messages SET state = 'replying';
          INSERT INTO turns SELECT id, 0, 'tools', 'not an answer', NULL, NULL FROM messages",
            "load", "answer turn"),
        ("UPDATE messages SET state = 'replying';
          INSERT INTO turns SELECT id, 0, 'answer', ' ', NULL, NULL FROM messages",
            "load", "answer text"),
        ("DELETE FROM messages", "history", "message history"),
        ("PRAGMA ignore_check_constraints = ON; UPDATE messages SET state = 'unknown'",
            "load", "message state"),
        ("PRAGMA ignore_check_constraints = ON;
          INSERT INTO turns SELECT id, 0, 'unknown', NULL, NULL, NULL FROM messages",
            "history", "turn kind"),
        ("PRAGMA ignore_check_constraints = ON;
          INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', 'unknown', 'body' FROM messages",
            "history", "tool outcome kind"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, char(1), 'tool', '{}', NULL, NULL FROM messages",
            "both", "provider call id"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', CAST(X'80' AS TEXT), '{}', NULL, NULL FROM messages",
            "both", "tool name"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', CAST(X'80' AS TEXT), NULL, NULL FROM messages",
            "both", "tool arguments"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, 'opaque format', 'opaque data' FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '[]', NULL, NULL FROM messages",
            "load", "tool arguments"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, 'opaque format', 'opaque data' FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{broken', NULL, NULL FROM messages",
            "load", "tool arguments"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 1, 'p', 'tool', '{}', NULL, NULL FROM messages",
            "load", "call position"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 2, 'q', 'tool', '{}', NULL, NULL FROM messages",
            "load", "call position"),
        ("INSERT INTO turns SELECT id, 0, 'answer', 'answer', NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', NULL, NULL FROM messages",
            "load", "turn kind"),
        ("PRAGMA ignore_check_constraints = ON;
          INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, -1, 'p', 'tool', '{}', 'succeeded', 'done' FROM messages;
          INSERT INTO calls SELECT id, 0, 1, 'q', 'tool', '{}', NULL, NULL FROM messages",
            "load", "call position"),
        ("PRAGMA foreign_keys = OFF;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', NULL, NULL FROM messages",
            "load", "turn kind"),
        ("PRAGMA foreign_keys = OFF;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', NULL, NULL FROM messages;
          INSERT INTO messages (id, conversation, question)
              SELECT zeroblob(16), conversation, 'other' FROM messages;
          INSERT INTO turns VALUES (zeroblob(16), 0, 'tools', NULL, NULL, NULL)",
            "load", "turn kind"),
        ("PRAGMA foreign_keys = OFF;
          INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 1, 0, 'p', 'tool', '{}', NULL, NULL FROM messages",
            "load", "turn kind"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', NULL, NULL FROM messages;
          UPDATE messages SET state = 'closed'",
            "outcome", "pending tool call"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO turns SELECT id, 1, 'answer', 'answer', NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', NULL, NULL FROM messages",
            "load", "turn position"),
        ("INSERT INTO turns SELECT id, 1, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 1, 0, 'p', 'tool', '{}', NULL, NULL FROM messages",
            "load", "turn position"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO turns SELECT id, 2, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', 'succeeded', 'done' FROM messages;
          INSERT INTO calls SELECT id, 2, 0, 'q', 'tool', '{}', NULL, NULL FROM messages",
            "load", "turn position"),
        ("PRAGMA ignore_check_constraints = ON;
          INSERT INTO turns SELECT id, -1, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO turns SELECT id, 1, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 1, 0, 'p', 'tool', '{}', NULL, NULL FROM messages",
            "load", "turn position"),
        ("INSERT INTO turns SELECT id, 1, 'answer', 'gap', NULL, NULL FROM messages", "history", "turn position"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages", "history", "tool turn without calls"),
        ("INSERT INTO turns SELECT id, 0, 'answer', 'answer', 'format', CAST(X'80' AS TEXT) FROM messages",
            "history", "continuation data"),
        ("INSERT INTO turns SELECT id, 0, 'answer', 'answer', CAST(X'80' AS TEXT), 'opaque' FROM messages",
            "history", "continuation format"),
        ("INSERT INTO turns SELECT id, 0, 'tools', ' ', NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', NULL, NULL FROM messages",
            "history", "turn text"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 1, 'p', 'tool', '{}', NULL, NULL FROM messages",
            "history", "call position"),
        ("INSERT INTO turns SELECT id, 0, 'tools', NULL, NULL, NULL FROM messages;
          INSERT INTO calls SELECT id, 0, 0, 'p', 'tool', '{}', 'failed', CAST(X'80' AS TEXT) FROM messages",
            "history", "tool outcome"),
    ] {
        let dir = private_dir();
        let first = request("1.1", "1.1", "first");
        SqliteConversationStore::open(dir.path()).unwrap().accept(&first).unwrap();
        let path = dir.path().join(FILE);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(sql).unwrap();
        drop(db);
        let before = fs::read(&path).unwrap();
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        if operation == "claim" {
            let result = store.claim(SLACK, &first.conversation.workspace, &first.conversation.channel, &[]);
            assert!(matches!(result, Ok(None)), "{sql}: {result:?}");
        } else {
            let refused = |result| {
                assert!(matches!(result, Err(LedgerError::Corrupt(cause)) if cause == label),
                    "{operation}: {sql}: {result:?}");
            };
            if matches!(operation, "load" | "both") {
                refused(store.load(first.id()).map(drop));
            }
            if matches!(operation, "history" | "both") {
                refused(store.history(first.id()).map(drop));
            }
            if operation == "load" && label == "tool arguments" {
                // Stored arguments are unused when replaying the opaque continuation.
                store.history(first.id()).unwrap();
            }
            if operation == "outcome" {
                refused(store.record_outcome(first.id(), 0, 0, &ToolOutcome::Succeeded("effect".into())));
            }
        }
        drop(store);
        assert_eq!(fs::read(path).unwrap(), before);
    }
}

#[test]
fn illegal_writes_leave_progress_unchanged_and_repeated_failure_keeps_attempts() {
    let dir = private_dir();
    let first = request("1.1", "1.1", "first");
    let id = first.id();
    let wrong = request("1.1", "1.2", "absent").id();
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    store.accept(&first).unwrap();
    let corrupt = |result| assert!(matches!(result, Err(LedgerError::Corrupt(_))));
    corrupt(store.close(id));
    corrupt(store.record_turn(id, 1, &answer("skipped")));
    let turn = Turn::Tools {
        text: None,
        calls: ToolCalls::new(vec![ToolCall {
            name: "test".into(),
            provider_id: ProviderCallId::parse("p").unwrap(),
            arguments: "{}".into(),
        }])
        .unwrap(),
        continuation: None,
    };
    store.record_turn(id, 0, &turn).unwrap();
    let original = store.load(id).unwrap();
    corrupt(store.record_turn(id, 1, &answer("pending")));
    let outcome = ToolOutcome::Succeeded("effect".into());
    corrupt(store.record_outcome(id, 0, 1, &outcome));
    corrupt(store.record_outcome(wrong, 0, 0, &outcome));
    corrupt(store.count_attempt(wrong, 0));
    corrupt(store.close(wrong));
    assert!(matches!(
        store.record_failure(wrong),
        Err(LedgerError::Corrupt(_))
    ));
    assert!(matches!(store.load(wrong), Err(LedgerError::Corrupt(_))));
    assert_eq!(store.load(id).unwrap(), original);
    store.record_outcome(id, 0, 0, &outcome).unwrap();
    store.record_turn(id, 1, &turn).unwrap();
    let original = store.load(id).unwrap();
    let result = store.record_outcome(id, 2, 0, &outcome);
    assert!(
        matches!(result, Err(LedgerError::Corrupt("pending tool call"))),
        "wrong turn: {result:?}"
    );
    assert_eq!(store.load(id).unwrap(), original);
    assert_eq!(store.record_failure(id).unwrap(), 0);
    store.count_attempt(id, 0).unwrap();
    drop(store);
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert_eq!(store.record_failure(id).unwrap(), 1);
    assert_eq!(store.load(id).unwrap().attempts, 1);
    store.close(id).unwrap();
    corrupt(store.count_attempt(id, 0));
    corrupt(store.record_turn(id, 2, &answer("closed")));
    corrupt(store.record_outcome(id, 1, 0, &outcome));
    assert!(matches!(
        store.record_failure(id),
        Err(LedgerError::Corrupt(_))
    ));
    assert!(matches!(store.load(id), Err(LedgerError::Corrupt(_))));
}

#[test]
fn checkpoint_replays_preserve_recorded_content_across_reopen() {
    let dir = private_dir();
    let first = request("1.1", "1.1", "first");
    let next = request("1.1", "1.2", "next");
    let id = first.id();
    let outcome = ToolOutcome::Succeeded("effect".into());
    let calls = ["one", "two"].map(|provider_id| ToolCall {
        name: "test".into(),
        provider_id: ProviderCallId::parse(provider_id).unwrap(),
        arguments: "{}".into(),
    });
    let opaque = Continuation {
        format: "test".into(),
        data: "opaque".into(),
    };
    let different_opaque = Continuation {
        data: "different".into(),
        ..opaque.clone()
    };
    let tool_turn = |text, continuation, calls: [ToolCall; 2]| Turn::Tools {
        text: Some(MessageText::parse(text).unwrap()),
        continuation: Some(continuation),
        calls: ToolCalls::new(calls.into()).unwrap(),
    };
    let turn = tool_turn("before tools", opaque.clone(), calls.clone());
    let answer_turn = |text, continuation| Turn::Answer {
        text: MessageText::parse(text).unwrap(),
        continuation: Some(continuation),
    };
    let final_turn = answer_turn("answer", opaque.clone());
    let first_history;
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        store.accept(&first).unwrap();
        store.accept(&next).unwrap();
        store.record_turn(id, 0, &turn).unwrap();
        store.record_outcome(id, 0, 0, &outcome).unwrap();
        store.record_outcome(id, 0, 1, &outcome).unwrap();
        store.count_attempt(id, 0).unwrap();
    }
    {
        let store = SqliteConversationStore::open(dir.path()).unwrap();
        store.record_turn(id, 0, &turn).unwrap();
        assert_eq!(
            store.load(id).unwrap().attempts,
            1,
            "turn replay reset the next step's reservation"
        );
        store.record_outcome(id, 0, 0, &outcome).unwrap();
        assert_eq!(
            store.load(id).unwrap().attempts,
            1,
            "outcome replay reset the next step's reservation"
        );
        store.count_attempt(id, 0).unwrap();
        assert!(matches!(
            store.count_attempt(id, 2),
            Err(LedgerError::Corrupt(_))
        ));
        assert_eq!(store.load(id).unwrap().attempts, 1);
        assert!(matches!(
            store.record_turn(id, 0, &answer("different")),
            Err(LedgerError::Corrupt(_))
        ));
        assert!(matches!(
            store.record_outcome(id, 0, 0, &ToolOutcome::Failed("effect".into())),
            Err(LedgerError::Corrupt(_))
        ));
        store.record_turn(id, 1, &final_turn).unwrap();
        let progress = store.load(id).unwrap();
        let history = store.history(id).unwrap();
        let absent = request("1.1", "1.3", "absent").id();
        for (message, turn, position) in [(absent, 0, 0), (id, 2, 0), (id, 0, 2)] {
            let result = store.record_outcome(message, turn, position, &outcome);
            assert!(
                matches!(result, Err(LedgerError::Corrupt("pending tool call"))),
                "wrong replay key ({message}, {turn}, {position}): {result:?}"
            );
        }
        let [one, two] = calls.clone();
        let changed_arguments = ToolCall {
            arguments: r#"{"changed":true}"#.into(),
            ..one.clone()
        };
        for (position, conflicting) in [
            (1, tool_turn("answer", opaque.clone(), calls.clone())),
            (0, tool_turn("different", opaque.clone(), calls.clone())),
            (
                0,
                tool_turn("before tools", different_opaque.clone(), calls),
            ),
            (
                0,
                tool_turn(
                    "before tools",
                    opaque.clone(),
                    [changed_arguments, two.clone()],
                ),
            ),
            (0, tool_turn("before tools", opaque.clone(), [two, one])),
            (1, answer_turn("different", opaque)),
            (1, answer_turn("answer", different_opaque)),
        ] {
            let result = store.record_turn(id, position, &conflicting);
            assert!(
                matches!(result, Err(LedgerError::Corrupt("next model turn"))),
                "conflicting turn {position}: {result:?}"
            );
        }
        assert!(matches!(
            store.record_outcome(id, 0, 0, &ToolOutcome::Succeeded("different".into())),
            Err(LedgerError::Corrupt(_))
        ));
        assert_eq!(store.load(id).unwrap(), progress);
        assert!(store.history(id).unwrap() == history);
        first_history = history;
        store.close(id).unwrap();
    }
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    store.close(id).unwrap();
    store.record_turn(id, 1, &final_turn).unwrap();
    assert!(matches!(
        store.close(next.id()),
        Err(LedgerError::Corrupt(_))
    ));
    assert_eq!(
        claim(&store, &next.conversation, &[]).unwrap().id,
        next.id()
    );
    let next_call = ToolCall {
        name: "next tool".into(),
        provider_id: ProviderCallId::parse("next").unwrap(),
        arguments: r#"{"next":true}"#.into(),
    };
    store
        .record_turn(
            next.id(),
            0,
            &Turn::Tools {
                text: None,
                calls: ToolCalls::new(vec![next_call.clone()]).unwrap(),
                continuation: None,
            },
        )
        .unwrap();
    let next_outcome = ToolOutcome::Failed("next result".into());
    store
        .record_outcome(next.id(), 0, 0, &next_outcome)
        .unwrap();
    let history = store.history(next.id()).unwrap();
    assert_eq!(history[..first_history.len()], first_history);
    assert_eq!(
        history[first_history.len()..],
        [
            ChatMessage::Question(next.text.clone()),
            ChatMessage::Turn(Turn::Tools {
                text: None,
                calls: ToolCalls::new(vec![RecordedCall {
                    call: next_call,
                    outcome: Some(next_outcome),
                }])
                .unwrap(),
                continuation: None,
            }),
        ]
    );
    store
        .record_turn(next.id(), 1, &answer("next answer"))
        .unwrap();
    store.close(next.id()).unwrap();
    assert!(claim(&store, &next.conversation, &[]).is_none());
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
            output.status.success() && stdout.lines().any(|line| line.ends_with(REFUSED)),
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
