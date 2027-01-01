use super::*;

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

    set_test_authorizer(store, authorize, operation);
}

fn set_test_authorizer(
    store: &SqliteConversationStore,
    callback: unsafe extern "C" fn(
        *mut std::ffi::c_void,
        std::ffi::c_int,
        *const std::ffi::c_char,
        *const std::ffi::c_char,
        *const std::ffi::c_char,
        *const std::ffi::c_char,
    ) -> std::ffi::c_int,
    context: Option<&'static std::ffi::CStr>,
) {
    use rusqlite::ffi;

    let connection = store.connection.lock().unwrap();
    // SAFETY: The guard holds the live connection exclusively. If installed, the
    // callback receives a pointer to a static C string.
    let result = unsafe {
        ffi::sqlite3_set_authorizer(
            connection.handle(),
            context.map(|_| callback),
            context.map_or(std::ptr::null_mut(), |name| name.as_ptr().cast_mut().cast()),
        )
    };
    assert_eq!(result, ffi::SQLITE_OK);
}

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

    set_test_authorizer(store, authorize, table);
}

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

#[test]
fn outcome_is_rolled_back_when_resetting_attempts_fails() {
    assert_second_update_rolls_back(c"messages", "record a tool outcome", 1, |store, id| {
        store.record_outcome(id, 0, 1, &ToolOutcome::Succeeded("second result".into()))
    });
}

#[test]
fn failure_is_rolled_back_when_completing_calls_fails() {
    assert_second_update_rolls_back(c"calls", "record a chat failure", 1, |store, id| {
        store.record_failure(id).map(drop)
    });
}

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
