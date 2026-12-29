//! Private Conversation history. Each taken question has at most one answer; a duplicate
//! changes neither its original text nor the Conversation it belongs to.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use hex_application::{
    ChatMessage, ChatRequest, ConversationStore, LedgerError, Role, StorageCause,
};
use hex_domain::{ConversationId, MessageId, MessageText};
use rusqlite::Connection;
use rusqlite::types::ValueRef;

use crate::control::euid;
use crate::ledger::{id, open_exclusive, storage, text};
use crate::private_state::private_file;

const FILE: &str = "conversations.sqlite";
const SCHEMA_VERSION: i64 = 1;
// Startup compares SQLite's stored SQL verbatim: even whitespace changes need a new version and upgrade.
const SCHEMA: &str = "
CREATE TABLE conversations (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    adapter TEXT NOT NULL,
    workspace TEXT NOT NULL,
    channel TEXT NOT NULL,
    root TEXT NOT NULL
) STRICT;
CREATE TABLE messages (
    position INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    conversation BLOB NOT NULL REFERENCES conversations (id),
    question TEXT NOT NULL,
    answer TEXT
) STRICT;
CREATE INDEX messages_by_conversation ON messages (conversation);
PRAGMA user_version = 1;
";

const CHECK_DUPLICATE: &str = "SELECT EXISTS (SELECT 1 FROM messages WHERE id = ?1)";
const INSERT_CONVERSATION: &str =
    "INSERT INTO conversations (id, adapter, workspace, channel, root)
    VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (id) DO NOTHING";
const INSERT_QUESTION: &str =
    "INSERT INTO messages (id, conversation, question) VALUES (?1, ?2, ?3)";
const UPDATE_ANSWER: &str = "UPDATE messages SET answer = ?2 WHERE id = ?1 AND answer IS NULL";
const SELECT_HISTORY: &str =
    "SELECT id, question, answer FROM messages WHERE conversation = ?1 ORDER BY position";

pub struct SqliteConversationStore {
    connection: Mutex<Connection>,
}

impl SqliteConversationStore {
    pub fn open(dir: &Path) -> Result<Self, LedgerError> {
        let owner = euid();
        let path = private_file(dir, FILE, owner)?;
        let private = |cause| LedgerError::Storage {
            during: "use the conversation state file (it must be yours, mode 600)",
            cause,
        };
        let metadata =
            fs::symlink_metadata(&path).map_err(|_| private(StorageCause::CannotOpen))?;
        if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o777 != 0o600 {
            return Err(private(StorageCause::PermissionDenied));
        }
        let connection = open_exclusive(&path, SCHEMA, SCHEMA_VERSION, None)?;
        let during = "check the conversation schema";
        let expected = Connection::open_in_memory().map_err(storage(during))?;
        expected.execute_batch(SCHEMA).map_err(storage(during))?;
        if schema_sql(&connection).map_err(storage(during))?
            != schema_sql(&expected).map_err(storage(during))?
        {
            return Err(LedgerError::Corrupt("conversation schema"));
        }
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }
}

fn schema_sql(connection: &Connection) -> rusqlite::Result<Vec<Option<String>>> {
    let mut statement = connection
        .prepare("SELECT sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY name")?;
    statement.query_map([], |row| row.get(0))?.collect()
}

impl ConversationStore for SqliteConversationStore {
    fn take(&self, request: &ChatRequest) -> Result<Option<Vec<ChatMessage>>, LedgerError> {
        let mut connection = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let tx = connection
            .transaction()
            .map_err(storage("start taking a message"))?;
        let message = request.id().to_bytes();
        let duplicate: bool = tx
            .query_row(CHECK_DUPLICATE, [message], |row| row.get(0))
            .map_err(storage("check for a duplicate message"))?;
        if duplicate {
            return Ok(None);
        }

        let conversation = &request.conversation;
        let key = ConversationId::derive(conversation);
        tx.execute(
            INSERT_CONVERSATION,
            (
                key.to_bytes(),
                conversation.adapter.as_str(),
                conversation.workspace.as_str(),
                conversation.channel.as_str(),
                conversation.root.as_str(),
            ),
        )
        .map_err(storage("record a conversation"))?;
        tx.execute(
            INSERT_QUESTION,
            (message, key.to_bytes(), request.text.as_str()),
        )
        .map_err(storage("record a question"))?;
        let messages = history(&tx, key)?;
        tx.commit().map_err(storage("commit the question"))?;
        Ok(Some(messages))
    }

    fn record_answer(&self, id: MessageId, text: &MessageText) -> Result<(), LedgerError> {
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let updated = connection
            .execute(UPDATE_ANSWER, (id.to_bytes(), text.as_str()))
            .map_err(storage("record an answer"))?;
        if updated == 0 {
            return Err(LedgerError::Corrupt("unanswered message"));
        }
        Ok(())
    }
}

fn history(connection: &Connection, key: ConversationId) -> Result<Vec<ChatMessage>, LedgerError> {
    let during = "read conversation history";
    let mut statement = connection
        .prepare(SELECT_HISTORY)
        .map_err(storage(during))?;
    let mut rows = statement.query([key.to_bytes()]).map_err(storage(during))?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next().map_err(storage(during))? {
        let column = |i| row.get_ref(i).map_err(storage(during));
        id(column(0)?, MessageId::from_bytes, "message id")?;
        messages.push(turn(Role::User, column(1)?, "question text")?);
        let answer = column(2)?;
        if answer != ValueRef::Null {
            messages.push(turn(Role::Assistant, answer, "answer text")?);
        }
    }
    Ok(messages)
}

fn turn(role: Role, value: ValueRef<'_>, what: &'static str) -> Result<ChatMessage, LedgerError> {
    let text = MessageText::parse(text(value, what)?).map_err(|_| LedgerError::Corrupt(what))?;
    Ok(ChatMessage { role, text })
}
