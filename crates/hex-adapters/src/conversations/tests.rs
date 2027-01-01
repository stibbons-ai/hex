use super::*;
use rusqlite::ffi;
use std::ffi::{CStr, c_char, c_int, c_void};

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

#[test]
fn acceptance_is_undetermined_when_the_transaction_cannot_start() {
    let (_dir, store, request) = acceptance_fixture();
    deny_statement(&store, Some(&(ffi::SQLITE_TRANSACTION, c"BEGIN", None)));
    assert!(matches!(
        store.accept(&request),
        Err(AcceptError::Undetermined(LedgerError::Storage {
            during: "start accepting a message",
            ..
        }))
    ));
}

#[test]
fn a_failed_commit_without_rollback_cannot_accept_a_phantom_question() {
    for deny_rollback in [false, true] {
        let (dir, store, request) = acceptance_fixture();
        let c = &request.conversation;
        let claim =
            |store: &SqliteConversationStore| store.claim(c.adapter, &c.workspace, &c.channel, &[]);
        deny_statement(
            &store,
            Some(if deny_rollback {
                &(ffi::SQLITE_TRANSACTION, c"ROLLBACK", None)
            } else {
                &(ffi::SQLITE_TRANSACTION, c"COMMIT", None)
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

        deny_statement(&store, None);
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

type Denial = (c_int, &'static CStr, Option<&'static CStr>);

fn deny_statement(store: &SqliteConversationStore, denial: Option<&'static Denial>) {
    unsafe extern "C" fn authorize(
        context: *mut c_void,
        action: c_int,
        table: *const c_char,
        column: *const c_char,
        _: *const c_char,
        _: *const c_char,
    ) -> c_int {
        // SAFETY: The installed callback's context points to a static Denial.
        let (denied_action, denied_table, denied_column) = unsafe { *context.cast::<Denial>() };
        if action != denied_action || table.is_null() {
            return ffi::SQLITE_OK;
        }
        // SAFETY: Non-null SQLite authorizer strings are NUL-terminated for the callback.
        let name = unsafe { CStr::from_ptr(table) };
        // Fail COMMIT first so SQLite attempts the ROLLBACK under test.
        if action == ffi::SQLITE_TRANSACTION && name == c"COMMIT"
            || name == denied_table
                && denied_column.is_none_or(|name| {
                    // SAFETY: A non-null column has the same SQLite string guarantee.
                    !column.is_null() && unsafe { CStr::from_ptr(column) } == name
                })
        {
            ffi::SQLITE_DENY
        } else {
            ffi::SQLITE_OK
        }
    }

    let connection = store.connection.lock().unwrap();
    // SAFETY: The guard holds the live connection exclusively. The callback, when installed,
    // receives a pointer to the static Denial that it only reads.
    let result = unsafe {
        ffi::sqlite3_set_authorizer(
            connection.handle(),
            if denial.is_some() {
                Some(authorize)
            } else {
                None
            },
            denial.map_or(std::ptr::null_mut(), |denial| {
                std::ptr::from_ref(denial).cast_mut().cast()
            }),
        )
    };
    assert_eq!(result, ffi::SQLITE_OK);
}

#[test]
fn acceptance_rolls_back_when_preparing_the_conversation_fails() {
    fn snapshot(store: &SqliteConversationStore) -> [Vec<Vec<rusqlite::types::Value>>; 2] {
        let connection = store.connection().unwrap();
        [
            "SELECT * FROM conversations ORDER BY id",
            "SELECT * FROM messages ORDER BY position",
        ]
        .map(|sql| {
            connection
                .prepare(sql)
                .unwrap()
                .query_map([], |row| {
                    (0..row.as_ref().column_count())
                        .map(|column| row.get(column))
                        .collect()
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        })
    }

    for (denial, during, existing) in [
        (
            &(ffi::SQLITE_INSERT, c"conversations", None),
            "record a conversation",
            false,
        ),
        (
            &(ffi::SQLITE_READ, c"messages", Some(c"conversation")),
            "check for orphaned messages",
            false,
        ),
        (
            &(ffi::SQLITE_READ, c"conversations", Some(c"adapter")),
            "check for a miskeyed conversation",
            false,
        ),
        (
            &(ffi::SQLITE_READ, c"conversations", Some(c"adapter")),
            "check the keyed conversation",
            true,
        ),
    ] {
        let (dir, store, mut request) = acceptance_fixture();
        if existing {
            assert!(store.accept(&request).unwrap());
            request.ts = MessageTs::parse("1.2").unwrap();
            request.text = MessageText::parse("follow-up question").unwrap();
        }
        let before = snapshot(&store);

        deny_statement(&store, Some(denial));
        let result = store.accept(&request);
        assert!(
            matches!(result, Err(AcceptError::Failed(LedgerError::Storage { during: actual, .. })) if actual == during),
            "{during}: {result:?}"
        );
        assert!(
            store.connection.lock().unwrap().is_autocommit(),
            "{during}: transaction still open"
        );
        deny_statement(&store, None);
        assert_eq!(snapshot(&store), before, "{during}: rows changed");
        drop(store);

        let store = SqliteConversationStore::open(dir.path()).unwrap();
        assert_eq!(snapshot(&store), before, "{during}: reopened rows changed");
        assert!(store.accept(&request).unwrap(), "{during}: retry rejected");
        let [conversations, messages] = snapshot(&store);
        assert_eq!(conversations.len(), 1, "{during}: conversation count");
        if existing {
            assert_eq!(conversations, before[0], "{during}: conversation changed");
        }
        assert_eq!(
            messages.len(),
            before[1].len() + 1,
            "{during}: message count"
        );
        assert_eq!(
            messages[..before[1].len()],
            before[1],
            "{during}: first question changed"
        );
        let connection = store.connection().unwrap();
        let question: String = connection
            .query_row(
                "SELECT m.question FROM messages m JOIN conversations c ON m.conversation = c.id
                 WHERE m.id = ?1 AND c.id = ?2 AND c.adapter = ?3 AND c.workspace = ?4
                   AND c.channel = ?5 AND c.root = ?6",
                (
                    request.id().to_bytes(),
                    ConversationId::derive(&request.conversation).to_bytes(),
                    request.conversation.adapter.as_str(),
                    request.conversation.workspace.as_str(),
                    request.conversation.channel.as_str(),
                    request.conversation.root.as_str(),
                ),
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(question, request.text.as_str(), "{during}: wrong question");
    }
}

fn call_position_fixture() -> (ModelTurn, [ToolCall; 4]) {
    let calls = ["first", "second", "third", "fourth"].map(|provider_id| ToolCall {
        provider_id: ProviderCallId::parse(provider_id).unwrap(),
        name: "test".into(),
        arguments: "{}".into(),
    });
    let turn = Turn::Tools {
        text: None,
        calls: ToolCalls::new(calls.to_vec()).unwrap(),
        continuation: None,
    };
    (turn, calls)
}

#[test]
fn call_positions_are_checked_once_per_turn_and_store_opening() {
    let (dir, store, request) = acceptance_fixture();
    store.accept(&request).unwrap();
    let id = request.id();
    let message = id.to_bytes();
    let (turn, calls) = call_position_fixture();
    let delete_call = |store: &SqliteConversationStore, turn: u32| {
        assert_eq!(
            store
                .connection()
                .unwrap()
                .execute(
                    "DELETE FROM calls WHERE message = ?1 AND turn = ?2 AND position = 2",
                    (message, turn),
                )
                .unwrap(),
            1
        );
    };
    let assert_pending = |store: &SqliteConversationStore, position: u32| {
        assert_eq!(
            store.load(id).unwrap().state,
            ChatState::AwaitingTool(PendingCall {
                turn: 0,
                position,
                call: calls[position as usize].clone(),
            })
        );
    };
    let outcome = ToolOutcome::Succeeded("effect".into());

    store.record_turn(id, 0, &turn).unwrap();
    assert_pending(&store, 0);
    delete_call(&store, 0);
    store.record_outcome(id, 0, 0, &outcome).unwrap();
    assert_pending(&store, 1);
    drop(store);

    let store = SqliteConversationStore::open(dir.path()).unwrap();
    assert!(matches!(
        store.load(id),
        Err(LedgerError::Corrupt("call position"))
    ));
    assert!(matches!(
        store.load(id),
        Err(LedgerError::Corrupt("call position"))
    ));

    // Restore the deleted fixture call, then complete the validated first turn.
    store
        .connection()
        .unwrap()
        .execute(
            "INSERT INTO calls (message, turn, position, provider_id, name, arguments)
         VALUES (?1, 0, 2, 'third', 'test', '{}')",
            [message],
        )
        .unwrap();
    assert_pending(&store, 1);
    for position in 1..4 {
        store.record_outcome(id, 0, position, &outcome).unwrap();
    }

    store.record_turn(id, 1, &turn).unwrap();
    delete_call(&store, 1);
    assert!(matches!(
        store.load(id),
        Err(LedgerError::Corrupt("call position"))
    ));

    store.record_failure(id).unwrap();
    store.close(id).unwrap();
    assert!(store.checked_call_positions.lock().unwrap().is_empty());
}

#[test]
fn call_position_checks_do_not_carry_over_between_messages() {
    let (_dir, store, mut request) = acceptance_fixture();
    let (turn, calls) = call_position_fixture();
    let first = request.id();
    store.accept(&request).unwrap();
    store.record_turn(first, 0, &turn).unwrap();

    request.ts = MessageTs::parse("2.1").unwrap();
    request.conversation.root = request.ts.clone();
    let second = request.id();
    store.accept(&request).unwrap();
    store.record_turn(second, 0, &turn).unwrap();
    assert_eq!(
        store
            .connection()
            .unwrap()
            .execute(
                "DELETE FROM calls WHERE message = ?1 AND turn = 0 AND position = 2",
                [second.to_bytes()],
            )
            .unwrap(),
        1
    );

    let assert_pending = |position: u32| {
        assert_eq!(
            store.load(first).unwrap().state,
            ChatState::AwaitingTool(PendingCall {
                turn: 0,
                position,
                call: calls[position as usize].clone(),
            })
        );
    };
    assert_pending(0);
    assert!(matches!(
        store.load(second),
        Err(LedgerError::Corrupt("call position"))
    ));

    store
        .record_outcome(first, 0, 0, &ToolOutcome::Succeeded("effect".into()))
        .unwrap();
    assert_pending(1);
}

fn assert_second_update_rolls_back(
    denial: &'static Denial,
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

    deny_statement(&store, Some(denial));
    let result = write(&store, id);
    deny_statement(&store, None);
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

#[test]
fn turn_is_rolled_back_when_resetting_attempts_fails() {
    assert_second_update_rolls_back(
        &(ffi::SQLITE_UPDATE, c"messages", None),
        "record a model turn",
        2,
        |store, id| {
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
        },
    );
}

#[test]
fn outcome_is_rolled_back_when_resetting_attempts_fails() {
    assert_second_update_rolls_back(
        &(ffi::SQLITE_UPDATE, c"messages", None),
        "record a tool outcome",
        1,
        |store, id| store.record_outcome(id, 0, 1, &ToolOutcome::Succeeded("second result".into())),
    );
}

#[test]
fn failure_is_rolled_back_when_completing_calls_fails() {
    assert_second_update_rolls_back(
        &(ffi::SQLITE_UPDATE, c"calls", None),
        "record a chat failure",
        1,
        |store, id| store.record_failure(id).map(drop),
    );
}

#[test]
fn standalone_writes_cannot_succeed_inside_a_leftover_transaction() {
    let (dir, store, request) = acceptance_fixture();
    assert!(store.accept(&request).unwrap());
    store.record_failure(request.id()).unwrap();
    let mut phantom = request.clone();
    phantom.ts = MessageTs::parse("1.2").unwrap();
    deny_statement(&store, Some(&(ffi::SQLITE_TRANSACTION, c"ROLLBACK", None)));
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

    deny_statement(&store, None);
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
