//! Private Conversation state. Questions and model, tool and reply checkpoints commit separately.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use hex_application::{
    ChatMessage, ChatProgress, ChatRequest, ChatState, ClaimedMessage, Continuation,
    ConversationStore, LedgerError, ModelTurn, PendingCall, ProviderCallId, RecordedCall,
    RecordedTurn, StorageCause, ToolCall, ToolCalls, ToolOutcome, Turn, UNRECORDED_OUTCOME,
};
use hex_domain::{
    ChatAdapter, ChatId, Conversation, ConversationId, MessageId, MessageText, MessageTs,
};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, Statement};

use crate::control::euid;
use crate::ledger::{id, open_exclusive_checked, storage, text};
use crate::object;
use crate::private_state::private_file;

const FILE: &str = "conversations.sqlite";
const SCHEMA_VERSION: i64 = 2;
// Stored SQL is compared verbatim. Keep the frozen v1 text, including whitespace.
const CONVERSATIONS_SCHEMA: &str = "
CREATE TABLE conversations (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    adapter TEXT NOT NULL,
    workspace TEXT NOT NULL,
    channel TEXT NOT NULL,
    root TEXT NOT NULL
) STRICT;
";
const WORK_V1: &str = "
CREATE TABLE messages (
    position INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    conversation BLOB NOT NULL REFERENCES conversations (id),
    question TEXT NOT NULL,
    answer TEXT
) STRICT;
CREATE INDEX messages_by_conversation ON messages (conversation);
";
const WORK_V2: &str = "
CREATE TABLE messages (
    position INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK (length(id) = 16),
    conversation BLOB NOT NULL REFERENCES conversations (id),
    question TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'working' CHECK (state IN ('working', 'replying', 'closed')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 4),
    failed INTEGER NOT NULL DEFAULT 0 CHECK (failed IN (0, 1)),
    CHECK (state != 'working' OR failed = 0)
) STRICT;
CREATE INDEX messages_by_conversation ON messages (conversation, position);
CREATE INDEX open_messages_by_conversation ON messages (conversation, position) WHERE state != 'closed';
CREATE TABLE turns (
    message BLOB NOT NULL REFERENCES messages (id),
    position INTEGER NOT NULL CHECK (position BETWEEN 0 AND 7),
    kind TEXT NOT NULL CHECK (kind IN ('answer', 'tools')),
    text TEXT,
    format TEXT,
    continuation TEXT,
    CHECK (kind != 'answer' OR text IS NOT NULL),
    CHECK ((format IS NULL) = (continuation IS NULL)),
    PRIMARY KEY (message, position)
) STRICT;
CREATE TABLE calls (
    message BLOB NOT NULL,
    turn INTEGER NOT NULL,
    position INTEGER NOT NULL CHECK (position BETWEEN 0 AND 4294967295),
    provider_id TEXT NOT NULL CHECK (length(provider_id) > 0),
    name TEXT NOT NULL,
    arguments TEXT NOT NULL,
    outcome_kind TEXT CHECK (outcome_kind IN ('succeeded', 'failed')),
    outcome TEXT,
    CHECK ((outcome_kind IS NULL) = (outcome IS NULL)),
    UNIQUE (message, turn, provider_id),
    PRIMARY KEY (message, turn, position),
    FOREIGN KEY (message, turn) REFERENCES turns (message, position)
) STRICT;
CREATE INDEX pending_calls ON calls (message, turn, position) WHERE outcome IS NULL;
";

const CLAIM: &str = "SELECT m.id, c.id, c.root, m.position
    FROM messages m LEFT JOIN conversations c ON m.conversation = c.id
    WHERE m.state != 'closed'
        AND (c.id IS NULL OR (c.adapter = ?1 AND c.workspace = ?2 AND c.channel = ?3))
        AND NOT EXISTS (SELECT 1 FROM messages earlier
            WHERE earlier.conversation = m.conversation AND earlier.state != 'closed'
                AND earlier.position < m.position)
    ORDER BY m.position";

#[derive(Debug)]
pub enum AcceptError {
    Undetermined(LedgerError),
    Failed(LedgerError),
}

pub struct SqliteConversationStore {
    connection: Mutex<Connection>,
    reported_corruption: Mutex<HashSet<i64>>,
}

impl SqliteConversationStore {
    pub fn open(dir: &Path) -> Result<Self, LedgerError> {
        let path = private_file(dir, FILE, euid())?;
        let private = |cause| LedgerError::Storage {
            during: "use the conversation state file (it must be yours, mode 600)",
            cause,
        };
        let metadata =
            fs::symlink_metadata(&path).map_err(|_| private(StorageCause::CannotOpen))?;
        if metadata.mode() & 0o777 != 0o600 {
            return Err(private(StorageCause::PermissionDenied));
        }
        let schema =
            format!("{CONVERSATIONS_SCHEMA}{WORK_V2}PRAGMA user_version = {SCHEMA_VERSION};");
        let connection =
            open_exclusive_checked(&path, &schema, SCHEMA_VERSION, true, |tx, found| {
                if found == 1 {
                    check_schema(tx, &format!("{CONVERSATIONS_SCHEMA}{WORK_V1}"))?;
                    tx.execute_batch(&format!(
                        "
                    ALTER TABLE messages RENAME TO messages_v1;
                    DROP INDEX messages_by_conversation;
                    {WORK_V2}
                    INSERT INTO messages (position, id, conversation, question, state)
                        SELECT position, id, conversation, question, 'closed' FROM messages_v1;
                    INSERT INTO turns (message, position, kind, text)
                        SELECT id, 0, 'answer', answer FROM messages_v1 WHERE answer IS NOT NULL;
                    DROP TABLE messages_v1;
                    PRAGMA user_version = {SCHEMA_VERSION};"
                    ))
                    .map_err(storage("upgrade the conversation schema"))?;
                }
                check_schema(tx, &schema)
            })?;
        Ok(Self {
            connection: Mutex::new(connection),
            reported_corruption: Mutex::default(),
        })
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>, LedgerError> {
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !ensure_autocommit(&connection) {
            return Err(LedgerError::Storage {
                during: "roll back an unfinished conversation transaction",
                cause: StorageCause::Other,
            });
        }
        Ok(connection)
    }

    /// Commits a new question, returning false if the message ID already exists.
    /// Before absence is confirmed, errors are `Undetermined`; later errors are `Failed`,
    /// including when neither a commit nor its verification succeeds.
    /// Refuses new questions if an existing Conversation's row is missing, has the wrong ID,
    /// or its ID points to a different thread.
    pub fn accept(&self, request: &ChatRequest) -> Result<bool, AcceptError> {
        let mut connection = self.connection().map_err(AcceptError::Undetermined)?;
        let tx = connection.transaction().map_err(|error| {
            AcceptError::Undetermined(storage("start accepting a message")(error))
        })?;
        let message = request.id().to_bytes();
        let duplicate = message_exists(&tx, message).map_err(|error| {
            AcceptError::Undetermined(storage("check for a duplicate message")(error))
        })?;
        if duplicate {
            return Ok(false);
        }
        let failed = |during| move |error| AcceptError::Failed(storage(during)(error));
        let conversation = &request.conversation;
        let key = ConversationId::derive(conversation).to_bytes();
        let coordinates = (
            key,
            conversation.adapter.as_str(),
            conversation.workspace.as_str(),
            conversation.channel.as_str(),
            conversation.root.as_str(),
        );
        let inserted = tx
            .execute(
                "INSERT INTO conversations (id, adapter, workspace, channel, root)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (id) DO NOTHING",
                coordinates,
            )
            .map_err(failed("record a conversation"))?;
        if inserted != 0
            && tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM messages WHERE conversation = ?1)",
                    [key],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(failed("check for orphaned messages"))?
        {
            return Err(AcceptError::Failed(LedgerError::Corrupt(
                "missing conversation",
            )));
        }
        // shortcut: full scan per new thread; add an index if thread counts make it slow.
        if inserted != 0
            && tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM conversations
                     WHERE id != ?1 AND adapter = ?2 AND workspace = ?3 AND channel = ?4 AND root = ?5)",
                    coordinates,
                    |row| row.get::<_, bool>(0),
                )
                .map_err(failed("check for a miskeyed conversation"))?
        {
            return Err(AcceptError::Failed(LedgerError::Corrupt("conversation id")));
        }
        if inserted == 0
            && !tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM conversations
                     WHERE id = ?1 AND adapter = ?2 AND workspace = ?3 AND channel = ?4 AND root = ?5)",
                    coordinates,
                    |row| row.get::<_, bool>(0),
                )
                .map_err(failed("check the keyed conversation"))?
        {
            return Err(AcceptError::Failed(LedgerError::Corrupt("conversation id")));
        }
        tx.execute(
            "INSERT INTO messages (id, conversation, question) VALUES (?1, ?2, ?3)",
            (message, key, request.text.as_str()),
        )
        .map_err(failed("record a question"))?;
        let committed = tx.commit();
        accepted_after_commit(&connection, message, committed).map_err(AcceptError::Failed)
    }

    /// Finds the oldest claimable message in scope. A thread head with an invalid message
    /// ID, an invalid Conversation root or ID, or a missing Conversation row is skipped
    /// unchanged and reported once per process. Later messages in that thread stay blocked.
    /// A missing Conversation row has no scope to check.
    /// The scheduler serializes this with changes to `busy`.
    pub fn claim(
        &self,
        adapter: ChatAdapter,
        workspace: &ChatId,
        channel: &ChatId,
        busy: &[ConversationId],
    ) -> Result<Option<ClaimedMessage>, LedgerError> {
        let connection = self.connection()?;
        let during = "find pending messages";
        let mut statement = connection.prepare(CLAIM).map_err(storage(during))?;
        let mut rows = statement
            .query((adapter.as_str(), workspace.as_str(), channel.as_str()))
            .map_err(storage(during))?;
        while let Some(row) = rows.next().map_err(storage(during))? {
            let decoded = (|| {
                let key = id(
                    column(row, 1, during)?,
                    ConversationId::from_bytes,
                    "conversation id",
                )?;
                if busy.contains(&key) {
                    return Ok(None);
                }
                let root = MessageTs::parse(text(column(row, 2, during)?, "conversation root")?)
                    .map_err(|_| LedgerError::Corrupt("conversation root"))?;
                let conversation = Conversation {
                    adapter,
                    workspace: workspace.clone(),
                    channel: channel.clone(),
                    root,
                };
                if ConversationId::derive(&conversation) != key {
                    return Err(LedgerError::Corrupt("conversation id"));
                }
                let id = id(column(row, 0, during)?, MessageId::from_bytes, "message id")?;
                Ok(Some(ClaimedMessage { id, conversation }))
            })();
            match decoded {
                Ok(Some(message)) => return Ok(Some(message)),
                Ok(None) => {}
                Err(error @ LedgerError::Corrupt(_)) => {
                    let position = row.get::<_, i64>(3).map_err(storage(during))?;
                    if self
                        .reported_corruption
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(position)
                    {
                        crate::diagnose!(
                            "hex-server: assistant: skipping message at position {position}: {error}"
                        );
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }
}

fn ensure_autocommit(connection: &Connection) -> bool {
    if connection.is_autocommit() {
        return true;
    }
    // A failed transaction's drop can also fail to roll it back.
    let _ = connection.execute_batch("ROLLBACK");
    connection.is_autocommit()
}

fn message_exists(connection: &Connection, message: [u8; 16]) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE id = ?1)",
        [message],
        |row| row.get(0),
    )
}

fn accepted_after_commit(
    connection: &Connection,
    message: [u8; 16],
    committed: rusqlite::Result<()>,
) -> Result<bool, LedgerError> {
    match committed {
        Ok(()) => Ok(true),
        // A commit can reach disk before SQLite reports a journal I/O error.
        Err(_)
            if ensure_autocommit(connection)
                && matches!(message_exists(connection, message), Ok(true)) =>
        {
            Ok(true)
        }
        Err(error) => Err(storage("commit the question")(error)),
    }
}

#[cfg(test)]
fn acceptance_fixture() -> (tempfile::TempDir, SqliteConversationStore, ChatRequest) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    let conversation = Conversation {
        adapter: ChatAdapter::new("slack"),
        workspace: ChatId::parse("T1").unwrap(),
        channel: ChatId::parse("D1").unwrap(),
        root: MessageTs::parse("1.1").unwrap(),
    };
    let request = ChatRequest {
        ts: conversation.root.clone(),
        conversation,
        text: MessageText::parse("question").unwrap(),
    };
    (dir, store, request)
}

#[cfg(test)]
#[test]
fn conversation_commits_are_flushed_through_the_drive_cache() {
    let (_dir, store, _) = acceptance_fixture();
    let connection = store.connection().unwrap();
    let pragma = |name: &str| -> i64 {
        connection
            .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(pragma("fullfsync"), 1, "fullfsync");
    assert_eq!(pragma("synchronous"), 2, "synchronous = FULL");
}

#[cfg(test)]
#[test]
fn an_uncertain_commit_is_accepted_only_if_its_message_can_be_read() {
    let (_dir, store, request) = acceptance_fixture();
    let failed_commit = || {
        Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR_FSYNC),
            None,
        ))
    };
    let message = request.id().to_bytes();
    let is_commit_error = |result| {
        assert!(matches!(
            result,
            Err(LedgerError::Storage {
                during: "commit the question",
                cause: StorageCause::Io
            })
        ))
    };
    is_commit_error(accepted_after_commit(
        &store.connection().unwrap(),
        message,
        failed_commit(),
    ));
    assert!(store.accept(&request).unwrap());
    assert!(accepted_after_commit(&store.connection().unwrap(), message, failed_commit()).unwrap());
    assert!(!store.accept(&request).unwrap());
    is_commit_error(accepted_after_commit(
        &Connection::open_in_memory().unwrap(),
        message,
        failed_commit(),
    ));
}

#[cfg(test)]
fn deny_transaction(store: &SqliteConversationStore, operation: Option<&'static std::ffi::CStr>) {
    use rusqlite::ffi;
    use std::ffi::{CStr, c_char, c_int, c_void};

    unsafe extern "C" fn authorize(
        denied: *mut c_void,
        action: c_int,
        operation: *const c_char,
        _: *const c_char,
        _: *const c_char,
        _: *const c_char,
    ) -> c_int {
        if action == ffi::SQLITE_TRANSACTION {
            // SAFETY: For SQLITE_TRANSACTION SQLite passes a NUL-terminated operation name.
            let name = unsafe { CStr::from_ptr(operation) };
            // SAFETY: The installed callback's context points to a static C string.
            if name == c"COMMIT" || name == unsafe { CStr::from_ptr(denied.cast()) } {
                return ffi::SQLITE_DENY;
            }
        }
        ffi::SQLITE_OK
    }

    let connection = store.connection.lock().unwrap();
    let context = operation.map_or(std::ptr::null_mut(), |name| name.as_ptr().cast_mut().cast());
    // SAFETY: The guard holds the live connection exclusively. If installed, the
    // callback reads a static string.
    let result = unsafe {
        ffi::sqlite3_set_authorizer(
            connection.handle(),
            operation.map(|_| authorize as _),
            context,
        )
    };
    assert_eq!(result, ffi::SQLITE_OK);
}

#[cfg(test)]
#[test]
fn acceptance_is_undetermined_when_the_transaction_cannot_start() {
    let (_dir, store, request) = acceptance_fixture();
    deny_transaction(&store, Some(c"BEGIN"));
    assert!(matches!(
        store.accept(&request),
        Err(AcceptError::Undetermined(LedgerError::Storage {
            during: "start accepting a message",
            ..
        }))
    ));
}

#[cfg(test)]
#[test]
fn a_failed_commit_without_rollback_cannot_accept_a_phantom_question() {
    for deny_rollback in [false, true] {
        let (dir, store, request) = acceptance_fixture();
        let c = &request.conversation;
        let claim =
            |store: &SqliteConversationStore| store.claim(c.adapter, &c.workspace, &c.channel, &[]);
        deny_transaction(
            &store,
            Some(if deny_rollback {
                c"ROLLBACK"
            } else {
                c"COMMIT"
            }),
        );
        let accepted = store.accept(&request);
        assert_eq!(
            store.connection.lock().unwrap().is_autocommit(),
            !deny_rollback
        );
        assert!(matches!(
            accepted,
            Err(AcceptError::Failed(LedgerError::Storage {
                during: "commit the question",
                ..
            }))
        ));
        if deny_rollback {
            assert!(matches!(
                store.accept(&request),
                Err(AcceptError::Undetermined(LedgerError::Storage {
                    during: "roll back an unfinished conversation transaction",
                    ..
                }))
            ));
            assert!(matches!(claim(&store), Err(LedgerError::Storage { .. })));
            assert!(matches!(
                store.load(request.id()),
                Err(LedgerError::Storage { .. })
            ));
        }

        deny_transaction(&store, None);
        assert!(claim(&store).unwrap().is_none());
        assert!(store.accept(&request).unwrap());
        assert_eq!(claim(&store).unwrap().unwrap().id, request.id());
        store.record_failure(request.id()).unwrap();
        store.close(request.id()).unwrap();
        drop(store);

        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert!(!store.accept(&request).unwrap());
        assert!(claim(&store).unwrap().is_none());
        assert_eq!(
            store.history(request.id()).unwrap(),
            [ChatMessage::Question(request.text)]
        );
    }
}

#[cfg(test)]
fn deny_update(store: &SqliteConversationStore, table: Option<&'static std::ffi::CStr>) {
    use rusqlite::ffi;
    use std::ffi::{CStr, c_char, c_int, c_void};

    unsafe extern "C" fn authorize(
        context: *mut c_void,
        action: c_int,
        table: *const c_char,
        _: *const c_char,
        _: *const c_char,
        _: *const c_char,
    ) -> c_int {
        if action != ffi::SQLITE_UPDATE {
            return ffi::SQLITE_OK;
        }
        // SAFETY: SQLite passes a NUL-terminated table name for SQLITE_UPDATE;
        // the context points to a static C string.
        if unsafe { CStr::from_ptr(table) == CStr::from_ptr(context.cast()) } {
            ffi::SQLITE_DENY
        } else {
            ffi::SQLITE_OK
        }
    }

    let connection = store.connection.lock().unwrap();
    // SAFETY: The guard holds the live connection, and the callback only reads
    // the static table name. No callback is installed for a null context.
    let result = unsafe {
        ffi::sqlite3_set_authorizer(
            connection.handle(),
            table.map(|_| authorize as _),
            table.map_or(std::ptr::null_mut(), |name| name.as_ptr().cast_mut().cast()),
        )
    };
    assert_eq!(result, ffi::SQLITE_OK);
}

#[cfg(test)]
fn assert_second_update_rolls_back(
    table: &'static std::ffi::CStr,
    during: &'static str,
    completed_calls: usize,
    write: impl Fn(&SqliteConversationStore, MessageId) -> Result<(), LedgerError>,
) {
    let (dir, store, request) = acceptance_fixture();
    let id = request.id();
    let calls = ["first", "second"].map(|provider_id| ToolCall {
        provider_id: ProviderCallId::parse(provider_id).unwrap(),
        name: "test".into(),
        arguments: "{}".into(),
    });
    store.accept(&request).unwrap();
    store
        .record_turn(
            id,
            0,
            &Turn::Tools {
                text: None,
                calls: ToolCalls::new(calls.into()).unwrap(),
                continuation: None,
            },
        )
        .unwrap();
    for (index, result) in (0..)
        .zip(["first result", "second result"])
        .take(completed_calls)
    {
        store
            .record_outcome(id, 0, index, &ToolOutcome::Succeeded(result.into()))
            .unwrap();
    }
    for attempt in 0..3 {
        store.count_attempt(id, attempt).unwrap();
    }
    let progress = store.load(id).unwrap();
    let history = store.history(id).unwrap();
    let unchanged = |store: &SqliteConversationStore| {
        assert_eq!(store.load(id).unwrap(), progress, "progress changed");
        assert_eq!(store.history(id).unwrap(), history, "history changed");
    };

    deny_update(&store, Some(table));
    let result = write(&store, id);
    deny_update(&store, None);
    assert!(
        matches!(result, Err(LedgerError::Storage { during: operation, .. }) if operation == during),
        "{result:?}"
    );
    unchanged(&store);
    drop(store);

    let store = SqliteConversationStore::open(dir.path()).unwrap();
    unchanged(&store);
    write(&store, id).unwrap();
}

#[cfg(test)]
#[test]
fn turn_is_rolled_back_when_resetting_attempts_fails() {
    assert_second_update_rolls_back(c"messages", "record a model turn", 2, |store, id| {
        store.record_turn(
            id,
            1,
            &Turn::Tools {
                text: None,
                calls: ToolCalls::new(vec![ToolCall {
                    provider_id: ProviderCallId::parse("third").unwrap(),
                    name: "test".into(),
                    arguments: "{}".into(),
                }])
                .unwrap(),
                continuation: None,
            },
        )
    });
}

#[cfg(test)]
#[test]
fn outcome_is_rolled_back_when_resetting_attempts_fails() {
    assert_second_update_rolls_back(c"messages", "record a tool outcome", 1, |store, id| {
        store.record_outcome(id, 0, 1, &ToolOutcome::Succeeded("second result".into()))
    });
}

#[cfg(test)]
#[test]
fn failure_is_rolled_back_when_completing_calls_fails() {
    assert_second_update_rolls_back(c"calls", "record a chat failure", 1, |store, id| {
        store.record_failure(id).map(drop)
    });
}

#[cfg(test)]
#[test]
fn standalone_writes_cannot_succeed_inside_a_leftover_transaction() {
    let (dir, store, request) = acceptance_fixture();
    assert!(store.accept(&request).unwrap());
    store.record_failure(request.id()).unwrap();
    let mut phantom = request.clone();
    phantom.ts = MessageTs::parse("1.2").unwrap();
    deny_transaction(&store, Some(c"ROLLBACK"));
    let _ = store.accept(&phantom);
    assert!(!store.connection.lock().unwrap().is_autocommit());
    assert!(matches!(
        store.count_attempt(request.id(), 0),
        Err(LedgerError::Storage { .. })
    ));
    assert!(matches!(
        store.close(request.id()),
        Err(LedgerError::Storage { .. })
    ));

    deny_transaction(&store, None);
    assert_eq!(store.load(request.id()).unwrap().attempts, 0);
    store.count_attempt(request.id(), 0).unwrap();
    drop(store);
    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert_eq!(store.load(request.id()).unwrap().attempts, 1);
    assert!(matches!(
        store.load(phantom.id()),
        Err(LedgerError::Corrupt(_))
    ));
}

type SchemaEntry = (String, String, String, Option<String>);

fn check_schema(connection: &Connection, schema: &str) -> Result<(), LedgerError> {
    let during = "check the conversation schema";
    fn schema_sql(connection: &Connection) -> rusqlite::Result<Vec<SchemaEntry>> {
        connection
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name")?
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect()
    }
    let expected = Connection::open_in_memory().map_err(storage(during))?;
    expected.execute_batch(schema).map_err(storage(during))?;
    if schema_sql(connection).map_err(storage(during))?
        != schema_sql(&expected).map_err(storage(during))?
    {
        return Err(LedgerError::Corrupt("conversation schema"));
    }
    Ok(())
}

impl ConversationStore for SqliteConversationStore {
    fn load(&self, message: MessageId) -> Result<ChatProgress, LedgerError> {
        let connection = self.connection()?;
        let during = "load message progress";
        let message = message.to_bytes();
        let (state, attempts, failed): (String, u32, bool) = connection
            .query_row(
                "SELECT state, attempts, failed FROM messages WHERE id = ?1 AND state != 'closed'",
                [message],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(storage(during))?
            .ok_or(LedgerError::Corrupt("open message"))?;
        let state = match (state.as_str(), failed) {
            ("working", false) => {
                let (turns, first, last): (u32, Option<i64>, Option<i64>) = connection
                    .query_row(
                        "SELECT count(*), min(position), max(position) FROM turns WHERE message = ?1",
                        [message],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .map_err(storage(during))?;
                let mut statement = connection
                    .prepare(
                        "SELECT c.position, c.provider_id, c.name, c.arguments, c.turn,
                                coalesce(t.kind = 'tools', 0)
                         FROM calls c LEFT JOIN turns t ON t.message = c.message AND t.position = c.turn
                         WHERE c.message = ?1 AND c.outcome IS NULL ORDER BY c.turn, c.position LIMIT 1",
                    )
                    .map_err(storage(during))?;
                let mut rows = statement.query([message]).map_err(storage(during))?;
                let pending = if let Some(row) = rows.next().map_err(storage(during))? {
                    if !row.get::<_, bool>(5).map_err(storage(during))? {
                        return Err(LedgerError::Corrupt("turn kind"));
                    }
                    let turn = row.get(4).map_err(storage(during))?;
                    if Some(i64::from(turn)) != last
                        || first != Some(0)
                        || last != Some(i64::from(turns) - 1)
                    {
                        return Err(LedgerError::Corrupt("turn position"));
                    }
                    let contiguous: bool = connection
                        .query_row(
                            "SELECT min(position) = 0 AND max(position) = count(*) - 1
                             FROM calls WHERE message = ?1 AND turn = ?2",
                            (message, turn),
                            |row| row.get(0),
                        )
                        .map_err(storage(during))?;
                    if !contiguous {
                        return Err(LedgerError::Corrupt("call position"));
                    }
                    let position = row.get(0).map_err(storage(during))?;
                    let call = tool_call(row, during)?;
                    if object(&call.arguments).is_none() {
                        return Err(LedgerError::Corrupt("tool arguments"));
                    }
                    Some(PendingCall {
                        turn,
                        position,
                        call,
                    })
                } else {
                    None
                };
                ChatState::Working { turns, pending }
            }
            ("replying", true) => ChatState::Replying(None),
            ("replying", false) => {
                let mut statement = connection.prepare(
                    "SELECT kind, text FROM turns WHERE message = ?1 ORDER BY position DESC LIMIT 1",
                ).map_err(storage(during))?;
                let mut rows = statement.query([message]).map_err(storage(during))?;
                let row = rows
                    .next()
                    .map_err(storage(during))?
                    .ok_or(LedgerError::Corrupt("answer turn"))?;
                if text(column(row, 0, during)?, "turn kind")? != "answer" {
                    return Err(LedgerError::Corrupt("answer turn"));
                }
                ChatState::Replying(Some(message_text(column(row, 1, during)?, "answer text")?))
            }
            _ => return Err(LedgerError::Corrupt("message state")),
        };
        Ok(ChatProgress { attempts, state })
    }

    fn history(&self, through: MessageId) -> Result<Vec<ChatMessage>, LedgerError> {
        let connection = self.connection()?;
        let during = "read conversation history";
        let mut statement = connection
            .prepare(
                "SELECT m.id, m.question FROM messages m JOIN messages target
             ON m.conversation = target.conversation AND m.position <= target.position
             WHERE target.id = ?1 ORDER BY m.position",
            )
            .map_err(storage(during))?;
        let mut rows = statement
            .query([through.to_bytes()])
            .map_err(storage(during))?;
        let mut messages = Vec::new();
        let mut reader = HistoryReader::new(&connection);
        while let Some(row) = rows.next().map_err(storage(during))? {
            let message = id(column(row, 0, during)?, MessageId::from_bytes, "message id")?;
            messages.push(ChatMessage::Question(message_text(
                column(row, 1, during)?,
                "question text",
            )?));
            messages.extend(
                reader
                    .turns(message.to_bytes())?
                    .into_iter()
                    .map(ChatMessage::Turn),
            );
        }
        if messages.is_empty() {
            return Err(LedgerError::Corrupt("message history"));
        }
        Ok(messages)
    }

    fn count_attempt(&self, id: MessageId, previous: u32) -> Result<(), LedgerError> {
        changed(
            self.connection()?.execute(
                "UPDATE messages SET attempts = ?2 + 1 WHERE id = ?1 AND state != 'closed'
                AND ?2 < 4 AND attempts IN (?2, ?2 + 1)",
                (id.to_bytes(), previous),
            ),
            "count a chat attempt",
            "attemptable message",
        )
    }

    fn record_turn(
        &self,
        id: MessageId,
        position: u32,
        turn: &ModelTurn,
    ) -> Result<(), LedgerError> {
        let during = "record a model turn";
        let mut connection = self.connection()?;
        let tx = connection.transaction().map_err(storage(during))?;
        let message = id.to_bytes();
        let (kind, body, calls, continuation) = match turn {
            Turn::Answer { text, continuation } => ("answer", Some(text), &[][..], continuation),
            Turn::Tools {
                text,
                calls,
                continuation,
            } => ("tools", text.as_ref(), calls.as_slice(), continuation),
        };
        let (format, data) = continuation.as_ref().map_or((None, None), |value| {
            (Some(value.format.as_str()), Some(value.data.as_str()))
        });
        let inserted = tx
            .execute(
                "INSERT INTO turns (message, position, kind, text, format, continuation)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 FROM messages WHERE id = ?1 AND state = 'working'
               AND ?2 = coalesce((SELECT max(position) + 1 FROM turns WHERE message = ?1), 0)
               AND NOT EXISTS (SELECT 1 FROM calls WHERE message = ?1 AND outcome IS NULL)",
                (
                    message,
                    position,
                    kind,
                    body.map(MessageText::as_str),
                    format,
                    data,
                ),
            )
            .map_err(storage(during))?;
        if inserted == 0 {
            let recorded = HistoryReader::new(&tx).turns(message)?;
            let identical = match recorded.get(position as usize) {
                Some(Turn::Answer {
                    text,
                    continuation: opaque,
                }) => kind == "answer" && body == Some(text) && continuation == opaque,
                Some(Turn::Tools {
                    text,
                    calls: recorded_calls,
                    continuation: opaque,
                }) => {
                    kind == "tools"
                        && body == text.as_ref()
                        && continuation == opaque
                        && recorded_calls
                            .as_slice()
                            .iter()
                            .map(|record| &record.call)
                            .eq(calls)
                }
                None => false,
            };
            return if identical {
                Ok(())
            } else {
                Err(LedgerError::Corrupt("next model turn"))
            };
        }
        if !calls.is_empty() {
            let mut insert = tx
                .prepare(
                    "INSERT INTO calls (message, turn, position, provider_id, name, arguments)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .map_err(storage(during))?;
            for (index, call) in calls.iter().enumerate() {
                let index =
                    u32::try_from(index).map_err(|_| LedgerError::Corrupt("call position"))?;
                insert
                    .execute((
                        message,
                        position,
                        index,
                        call.provider_id.as_str(),
                        &call.name,
                        &call.arguments,
                    ))
                    .map_err(storage(during))?;
            }
        }
        let state = if kind == "answer" {
            "replying"
        } else {
            "working"
        };
        tx.execute(
            "UPDATE messages SET state = ?2, attempts = 0 WHERE id = ?1",
            (message, state),
        )
        .map_err(storage(during))?;
        tx.commit().map_err(storage(during))
    }

    fn record_outcome(
        &self,
        id: MessageId,
        turn: u32,
        call: u32,
        outcome: &ToolOutcome,
    ) -> Result<(), LedgerError> {
        let during = "record a tool outcome";
        let mut connection = self.connection()?;
        let tx = connection.transaction().map_err(storage(during))?;
        let message = id.to_bytes();
        let (kind, body) = match outcome {
            ToolOutcome::Succeeded(body) => ("succeeded", body),
            ToolOutcome::Failed(body) => ("failed", body),
        };
        let key = (message, turn, call, kind, body);
        let updated = tx
            .execute(
                "UPDATE calls SET outcome_kind = ?4, outcome = ?5
             WHERE message = ?1 AND turn = ?2 AND position = ?3 AND outcome IS NULL
                AND (SELECT state FROM messages WHERE id = ?1) = 'working'",
                key,
            )
            .map_err(storage(during))?;
        if updated == 0 {
            let identical = tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM calls WHERE message = ?1 AND turn = ?2
                 AND position = ?3 AND outcome_kind = ?4 AND outcome = ?5)",
                    key,
                    |row| row.get::<_, bool>(0),
                )
                .map_err(storage(during))?;
            return if identical {
                Ok(())
            } else {
                Err(LedgerError::Corrupt("pending tool call"))
            };
        }
        tx.execute("UPDATE messages SET attempts = 0 WHERE id = ?1", [message])
            .map_err(storage(during))?;
        tx.commit().map_err(storage(during))
    }

    fn record_failure(&self, id: MessageId) -> Result<u32, LedgerError> {
        let during = "record a chat failure";
        let mut connection = self.connection()?;
        let tx = connection.transaction().map_err(storage(during))?;
        let message = id.to_bytes();
        let attempts = tx.query_row(
            "UPDATE messages SET state = 'replying', attempts = CASE WHEN failed THEN attempts ELSE 0 END, failed = 1
             WHERE id = ?1 AND state != 'closed' RETURNING attempts",
            [message], |row| row.get(0),
        ).optional().map_err(storage(during))?.ok_or(LedgerError::Corrupt("open message"))?;
        tx.execute(
            "UPDATE calls SET outcome_kind = 'failed', outcome = ?2 WHERE message = ?1 AND outcome IS NULL",
            (message, UNRECORDED_OUTCOME),
        ).map_err(storage(during))?;
        tx.commit().map_err(storage(during))?;
        Ok(attempts)
    }

    fn close(&self, id: MessageId) -> Result<(), LedgerError> {
        changed(self.connection()?.execute(
            "UPDATE messages SET state = 'closed', attempts = 0 WHERE id = ?1 AND state IN ('replying', 'closed')",
            [id.to_bytes()],
        ), "close a chat message", "replying message")
    }
}

fn changed(
    rows: rusqlite::Result<usize>,
    during: &'static str,
    what: &'static str,
) -> Result<(), LedgerError> {
    if rows.map_err(storage(during))? == 1 {
        Ok(())
    } else {
        Err(LedgerError::Corrupt(what))
    }
}

fn column<'a>(
    row: &'a Row<'_>,
    index: usize,
    during: &'static str,
) -> Result<ValueRef<'a>, LedgerError> {
    row.get_ref(index).map_err(storage(during))
}

fn message_text(value: ValueRef<'_>, what: &'static str) -> Result<MessageText, LedgerError> {
    MessageText::parse(text(value, what)?).map_err(|_| LedgerError::Corrupt(what))
}

struct HistoryReader<'a> {
    connection: &'a Connection,
    turns: Option<Statement<'a>>,
    calls: Option<Statement<'a>>,
}

impl<'a> HistoryReader<'a> {
    fn new(connection: &'a Connection) -> Self {
        Self {
            connection,
            turns: None,
            calls: None,
        }
    }

    fn turns(&mut self, message: [u8; 16]) -> Result<Vec<RecordedTurn>, LedgerError> {
        let during = "read model turns";
        let statement = match &mut self.turns {
            Some(statement) => statement,
            slot => slot.insert(self.connection.prepare(
                "SELECT position, kind, text, format, continuation FROM turns WHERE message = ?1 ORDER BY position",
            ).map_err(storage(during))?),
        };
        let mut rows = statement.query([message]).map_err(storage(during))?;
        let mut turns = Vec::new();
        while let Some(row) = rows.next().map_err(storage(during))? {
            let value = |i| column(row, i, during);
            let position: u32 = row.get(0).map_err(storage(during))?;
            if position as usize != turns.len() {
                return Err(LedgerError::Corrupt("turn position"));
            }
            let continuation = match (value(3)?, value(4)?) {
                (ValueRef::Null, ValueRef::Null) => None,
                (format, data) => Some(Continuation {
                    format: text(format, "continuation format")?.into(),
                    data: text(data, "continuation data")?.into(),
                }),
            };
            let body = value(2)?;
            turns.push(match text(value(1)?, "turn kind")? {
                "answer" => Turn::Answer {
                    text: message_text(body, "answer text")?,
                    continuation,
                },
                "tools" => Turn::Tools {
                    text: if body == ValueRef::Null {
                        None
                    } else {
                        Some(message_text(body, "turn text")?)
                    },
                    calls: calls(self.connection, &mut self.calls, message, position)?,
                    continuation,
                },
                _ => return Err(LedgerError::Corrupt("turn kind")),
            });
        }
        Ok(turns)
    }
}

fn calls<'a>(
    connection: &'a Connection,
    statement: &mut Option<Statement<'a>>,
    message: [u8; 16],
    turn: u32,
) -> Result<ToolCalls<RecordedCall>, LedgerError> {
    let during = "read tool calls";
    let statement = match statement {
        Some(statement) => statement,
        slot => slot.insert(
            connection
                .prepare(
                    "SELECT position, provider_id, name, arguments, outcome_kind, outcome
         FROM calls WHERE message = ?1 AND turn = ?2 ORDER BY position",
                )
                .map_err(storage(during))?,
        ),
    };
    let mut rows = statement.query((message, turn)).map_err(storage(during))?;
    let mut calls = Vec::new();
    while let Some(row) = rows.next().map_err(storage(during))? {
        let value = |i| column(row, i, during);
        let position: u32 = row.get(0).map_err(storage(during))?;
        if position as usize != calls.len() {
            return Err(LedgerError::Corrupt("call position"));
        }
        let outcome = match (value(4)?, value(5)?) {
            (ValueRef::Null, ValueRef::Null) => None,
            (kind, body) => {
                let body = text(body, "tool outcome")?.into();
                Some(match text(kind, "tool outcome kind")? {
                    "succeeded" => ToolOutcome::Succeeded(body),
                    "failed" => ToolOutcome::Failed(body),
                    _ => return Err(LedgerError::Corrupt("tool outcome kind")),
                })
            }
        };
        calls.push(RecordedCall {
            call: tool_call(row, during)?,
            outcome,
        });
    }
    ToolCalls::new(calls).ok_or(LedgerError::Corrupt("tool turn without calls"))
}

fn tool_call(row: &Row<'_>, during: &'static str) -> Result<ToolCall, LedgerError> {
    Ok(ToolCall {
        provider_id: ProviderCallId::parse(text(column(row, 1, during)?, "provider call id")?)
            .ok_or(LedgerError::Corrupt("provider call id"))?,
        name: text(column(row, 2, during)?, "tool name")?.into(),
        arguments: text(column(row, 3, during)?, "tool arguments")?.into(),
    })
}
