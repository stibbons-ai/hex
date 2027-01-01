//! Slack assistant walkthrough over real processes: the built `hex-server` against controlled
//! peers on loopback. One HTTP peer plays the Slack Web API and the Anthropic Messages API;
//! one WebSocket peer plays Socket Mode. No credentials or traffic leave the machine; every
//! token, question and answer is a sentinel the test looks for afterwards.

use std::fs::{self, File};
use std::net::TcpListener;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::sleep;
use std::time::{Duration, Instant};

use hex_adapters::conversations::SqliteConversationStore;
use hex_adapters::slack::ADAPTER;
use hex_application::{ChatRequest, ConversationStore, FAILURE_REPLY, LedgerError};
use hex_domain::{ChatId, Conversation, MessageText, MessageTs};
use rusqlite::Connection;
use serde_json::{Value, json};
use tungstenite::Message;

#[path = "support/assistant_peer.rs"]
pub mod assistant_peer;
use assistant_peer::slack::{API_KEY, APP_TOKEN, BOT_TOKEN, DM, MODEL, TEAM, TOKENS, USER};
use assistant_peer::{CANARY, Home, HttpPeer, Model, Typing, WsPeer, assert_clean, status};

/// The example's commented assistant block, once uncommented, passes validation and the
/// credential and state checks; the service then stops at the test socket's missing directory.
#[test]
fn the_example_assistant_settings_are_valid() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/hex.example.toml");
    let example = fs::read_to_string(example).unwrap();
    let (head, block) = example.split_at(example.find("# [slack]").unwrap());
    let block: String = block
        .lines()
        .map(|line| format!("{}\n", line.trim_start_matches('#').trim_start()))
        .collect();
    let home = Home::default();
    let config = home.dir.path().join("example.toml");
    let head = head
        .replace(
            "# state = \"/Users/you/.local/state/hex\"",
            &format!("state = \"{}\"", home.state().display()),
        )
        .replace(
            "socket = \"/Users/you/.local/state/hex/hex.sock\"",
            &format!(
                "socket = \"{}/missing/hex.sock\"",
                home.dir.path().display()
            ),
        );
    fs::write(&config, format!("{head}{block}")).unwrap();
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(log.contains("its directory does not exist"), "{log}");
}

/// A test that fails while the service runs leaves no process behind.
#[test]
fn a_dropped_service_is_killed_and_reaped() {
    let peer = HttpPeer::start(1);
    let home = Home::default();
    let service = home.spawn(&home.configure(peer.port, |c| c), &TOKENS);
    peer.wait_for("/api/apps.connections.open", 1);
    let pid = service.pid();
    drop(service);
    // SAFETY: kill(2) with signal 0 only asks whether the pid exists; a zombie still would.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

/// A settings edit, the credentials in the environment, and the expected diagnostic.
type Case = (
    fn(String) -> String,
    &'static [(&'static str, &'static str)],
    &'static str,
);

/// Unusable assistant settings or credentials stop the service before it serves or calls
/// anything, naming only the setting or variable.
#[test]
fn unusable_assistant_settings_fail_closed() {
    let peer = HttpPeer::start(1);
    let cases: [Case; 5] = [
        (
            |c| c.replace(&format!("[\"{USER}\"]"), "[]"),
            &TOKENS,
            "setting `slack.allowed_users` must list exactly one",
        ),
        (
            |c| c.replace(&format!("allowed_users = [\"{USER}\"]\n"), ""),
            &TOKENS,
            "missing setting `slack.allowed_users`",
        ),
        (
            |c| c.replace(&format!("\"{DM}\""), "\"C0PUBLIC\""),
            &TOKENS,
            "setting `slack.main_channel` must be the Slack ID of a direct message",
        ),
        (|c| c, &TOKENS[1..], "HEX_SLACK_APP_TOKEN is not set"),
        (
            |c| c,
            &[
                ("HEX_SLACK_APP_TOKEN", BOT_TOKEN),
                ("HEX_SLACK_BOT_TOKEN", BOT_TOKEN),
                ("HEX_ANTHROPIC_API_KEY", API_KEY),
            ],
            "HEX_SLACK_APP_TOKEN must be a token starting with `xapp-`",
        ),
    ];
    for (edit, env, want) in cases {
        let home = Home::default();
        let config = home.configure(peer.port, edit);
        assert_eq!(home.spawn(&config, env).exit_code(), Some(1));
        let log = home.stderr();
        assert!(log.contains(want), "{want}: {log}");
        assert_clean(&log);
        assert!(!home.socket().exists());
    }
    assert!(peer.no_requests(), "a peer was called");
}

#[test]
fn four_busy_workers_do_not_drop_seventeen_waiting_messages() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    peer.set(Typing::Unsupported, Model::Stalled);
    let ts = |n: usize| format!("{}.000100", 600 + n);
    for n in 0..4 {
        slack.dm(USER, &format!("QUESTION-{n} in flight"), &ts(n), None);
    }
    peer.wait_for("/v1/messages", 4);
    for n in 4..21 {
        slack.dm(USER, &format!("QUESTION-{n} waiting"), &ts(n), None);
    }

    assert_eq!(peer.seen("/v1/messages").len(), 4);
    peer.set(Typing::Unsupported, Model::Answers);
    peer.wait_for("/api/chat.postMessage", 21);
    service.stop();
    let mut answered: Vec<String> = peer
        .seen("/api/chat.postMessage")
        .iter()
        .map(|p| p.body["thread_ts"].as_str().unwrap().to_owned())
        .collect();
    answered.sort();
    assert_eq!(answered, (0..21).map(ts).collect::<Vec<_>>());
    assert_eq!(peer.seen("/v1/messages").len(), 21);

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-20 redelivered", &ts(20), None);
    service.stop();
    assert_eq!(peer.seen("/v1/messages").len(), 21);
    assert_eq!(peer.seen("/api/chat.postMessage").len(), 21);
    let log = home.stderr();
    assert_clean(&log);
    assert!(log.contains("duplicate message ignored"), "{log}");
}

/// SIGTERM ends the wait between refused connection attempts at once, not after the backoff.
#[test]
fn shutdown_interrupts_the_reconnect_backoff() {
    let peer = HttpPeer::start(1);
    // A code Slack does not define is logged as unknown, never echoed.
    let mut opens = vec![json!({"ok": false, "error": "private_message_canary"})];
    opens.extend(vec![json!({"ok": false, "error": "invalid_auth"}); 9]);
    peer.script_opens(opens);
    let home = Home::default();
    let service = home.spawn(&home.configure(peer.port, |c| c), &TOKENS);
    // After the third refusal the service waits 4 s before the next attempt.
    peer.wait_for("/api/apps.connections.open", 3);
    sleep(Duration::from_millis(200));
    // SAFETY: plain kill(2) on our own child's pid.
    assert_eq!(unsafe { libc::kill(service.pid(), libc::SIGTERM) }, 0);
    let signalled = Instant::now();
    assert_eq!(service.exit_code(), Some(0));
    assert!(
        signalled.elapsed() < Duration::from_secs(1),
        "{:?}",
        signalled.elapsed()
    );
    assert_eq!(peer.seen("/api/apps.connections.open").len(), 3);
    let log = home.stderr();
    assert_clean(&log);
    assert!(!log.contains("canary"), "{log}");
    assert_eq!(
        log.matches("connection failed: apps.connections.open: channel failed the call: unknown")
            .count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.matches(
            "connection failed: apps.connections.open: channel refused the call: invalid_auth"
        )
        .count(),
        2,
        "{log}"
    );
    assert!(log.ends_with("hex-server: stopped\n"), "{log}");
}

#[test]
fn only_the_allowed_user_gets_one_answer_in_the_originating_thread() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    // Slack first refuses the app token, then hands out a URL hex must not use.
    peer.script_opens([
        json!({"ok": false, "error": "invalid_auth"}),
        json!({"ok": true, "url": "ws://10.0.0.1/link/?ticket=t0"}),
    ]);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();

    let opened = peer.seen("/api/apps.connections.open");
    assert_eq!(opened.len(), 3);
    assert!(
        opened
            .iter()
            .all(|o| o.headers["authorization"] == format!("Bearer {APP_TOKEN}"))
    );

    // Everything here is acknowledged and dropped before content is read or logged.
    let dm = |user: &str| {
        json!({"type": "message", "channel": DM, "channel_type": "im", "user": user,
               "text": format!("{CANARY} please answer"), "ts": "100.000001"})
    };
    let with = |mut event: Value, key: &str, value: Value| {
        event[key] = value;
        event
    };
    slack.event(TEAM, dm("U0STRANGER"));
    slack.event(TEAM, with(dm(USER), "user", Value::Null));
    // The allowed user, in a direct message that is not the configured one.
    slack.event(TEAM, with(dm(USER), "channel", json!("D0ELSEWHERE")));
    slack.event(
        TEAM,
        with(
            with(dm(USER), "channel", json!("C0PUBLIC")),
            "channel_type",
            json!("channel"),
        ),
    );
    slack.event(
        TEAM,
        with(
            with(dm(USER), "channel", json!("G0GROUP")),
            "channel_type",
            json!("mpim"),
        ),
    );
    slack.event(TEAM, with(dm(USER), "bot_id", json!("B0HEX")));
    slack.event(TEAM, with(dm(USER), "subtype", json!("bot_message")));
    slack.event(TEAM, with(dm(USER), "subtype", json!("message_changed")));
    slack.event("T0OTHER", dm(USER));
    slack.event(TEAM, with(dm(USER), "type", json!("app_mention")));
    slack.send(
        "slash_commands",
        json!({"team_id": TEAM, "user_id": USER, "text": CANARY}),
    );

    // The allowed root message, with typing unsupported by the channel.
    slack.dm(
        USER,
        "QUESTION-1 is a &lt; b &amp;&amp; c?",
        "200.000100",
        None,
    );
    let posts = peer.wait_for("/api/chat.postMessage", 1);
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 1, "the model saw a denied message");
    assert_eq!(asked[0].headers["x-api-key"], API_KEY);
    assert_eq!(asked[0].headers["anthropic-version"], "2026-10-21");
    assert_eq!(
        asked[0].body,
        json!({"model": MODEL, "max_tokens": 256,
               "messages": [{"role": "user", "content": "QUESTION-1 is a < b && c?"}]})
    );
    let typing = peer.seen("/api/assistant.threads.setStatus");
    assert_eq!(typing.len(), 1);
    assert_eq!(
        typing[0].headers["authorization"],
        format!("Bearer {BOT_TOKEN}")
    );
    assert_eq!(
        (&typing[0].body["channel_id"], &typing[0].body["thread_ts"]),
        (&json!(DM), &json!("200.000100"))
    );
    assert_eq!(
        posts[0].headers["authorization"],
        format!("Bearer {BOT_TOKEN}")
    );
    assert_eq!(
        posts[0].body,
        json!({"channel": DM, "thread_ts": "200.000100", "text": "ANSWER-1 from the model: &lt;!here&gt; &amp; co"})
    );

    // A reply in that thread, while the typing indication stalls past its deadline.
    peer.set(Typing::Stalled, Model::Answers);
    slack.dm(
        USER,
        "QUESTION-2 and next month?",
        "200.000300",
        Some("200.000100"),
    );
    let posts = peer.wait_for("/api/chat.postMessage", 2);
    assert_eq!(
        posts[1].body,
        json!({"channel": DM, "thread_ts": "200.000100", "text": "ANSWER-2 from the model: &lt;!here&gt; &amp; co"})
    );

    let asked = peer.seen("/v1/messages");
    assert_eq!(
        asked[1].body,
        json!({"model": MODEL, "max_tokens": 256, "messages": [
            {"role": "user", "content": "QUESTION-1 is a < b && c?"},
            {"role": "assistant", "content": [{"type":"text","text":"ANSWER-1 from the model: <!here> & co"}]},
            {"role": "user", "content": "QUESTION-2 and next month?"},
        ]})
    );

    // A failing model is explained once in its own thread, with nothing from the provider.
    peer.set(Typing::Unsupported, Model::Down);
    slack.dm(USER, "QUESTION-3 hello?", "300.000100", None);
    let posts = peer.wait_for("/api/chat.postMessage", 3);
    assert_eq!(
        posts[2].body,
        json!({"channel": DM, "thread_ts": "300.000100", "text": "Sorry, I could not answer that just now. Please try again in a moment."})
    );

    assert_eq!(
        peer.seen("/v1/messages")[2].body["messages"],
        json!([{"role": "user", "content": "QUESTION-3 hello?"}])
    );

    // Denied traffic after answers still has no effect; the local control socket still works.
    slack.event(TEAM, dm("U0STRANGER"));
    assert!(status(&home.socket()).starts_with("status running"));

    // Slack asks to reconnect: the service opens a new connection and keeps answering.
    peer.set(Typing::Unsupported, Model::Answers);
    slack.send("disconnect", Value::Null);
    let mut slack = ws.next();
    assert_eq!(peer.seen("/api/apps.connections.open").len(), 4);
    // An envelope that is not JSON is ignored without an acknowledgement.
    slack
        .socket
        .send(Message::text(format!("{CANARY} not an envelope")))
        .unwrap();
    slack.dm(USER, "QUESTION-4 still there?", "400.000100", None);
    let posts = peer.wait_for("/api/chat.postMessage", 4);
    assert_eq!(
        posts[3].body,
        json!({"channel": DM, "thread_ts": "400.000100", "text": "ANSWER-3 from the model: &lt;!here&gt; &amp; co"})
    );

    // Slack closes the connection: the service opens a new one and keeps answering.
    slack.socket.close(None).unwrap();
    let mut slack = ws.next();
    assert_eq!(peer.seen("/api/apps.connections.open").len(), 5);
    slack.dm(USER, "QUESTION-5 and now?", "500.000100", None);
    let posts = peer.wait_for("/api/chat.postMessage", 5);
    assert_eq!(
        posts[4].body,
        json!({"channel": DM, "thread_ts": "500.000100", "text": "ANSWER-4 from the model: &lt;!here&gt; &amp; co"})
    );

    // SIGTERM stops the service promptly.
    // SAFETY: plain kill(2) on our own child's pid.
    assert_eq!(unsafe { libc::kill(service.pid(), libc::SIGTERM) }, 0);
    let signalled = Instant::now();
    assert_eq!(service.exit_code(), Some(0));
    assert!(
        signalled.elapsed() < Duration::from_secs(5),
        "{:?}",
        signalled.elapsed()
    );

    // Exactly four attempts for the failing model, and one post per admitted message.
    assert_eq!(peer.seen("/v1/messages").len(), 8);
    assert_eq!(peer.seen("/api/assistant.threads.setStatus").len(), 8);
    let posts = peer.seen("/api/chat.postMessage");
    assert_eq!(posts.len(), 5);
    assert!(
        posts
            .iter()
            .chain(&peer.seen("/api/assistant.threads.setStatus"))
            .all(|p| {
                [&p.body["channel"], &p.body["channel_id"]]
                    .iter()
                    .all(|c| c.is_null() || **c == json!(DM))
            }),
        "an effect reached another direct message"
    );
    assert!(posts.iter().all(|p| !p.body.to_string().contains(CANARY)));

    let log = home.stderr();
    assert_clean(&log);
    for line in [
        "event ignored: sender not allowed",
        "event ignored: not in a direct message",
        "event ignored: not in the configured direct message",
        "event ignored: from a bot or app",
        "event ignored: an edit, deletion or system message",
        "event ignored: from another workspace",
        "event ignored: not a message event",
        "envelope ignored: not an Events API event",
        "typing indication failed: channel refused the call: method_not_supported_for_channel_type",
        "typing indication failed: channel call timed out",
        "retrying: no answer: model provider unavailable (HTTP 500)",
        "terminal: no answer: model provider unavailable (HTTP 500)",
        "connection failed: apps.connections.open: channel refused the call: invalid_auth",
        "connection failed: apps.connections.open: unusable URL",
        "unreadable envelope ignored",
        "reconnecting: Slack asked to reconnect",
        "reconnecting: Slack closed the connection",
        "reply posted",
    ] {
        assert!(log.contains(line), "{line}: {log}");
    }
    assert_eq!(
        log.matches("event ignored: sender not allowed").count(),
        3,
        "{log}"
    );
    assert!(log.ends_with("hex-server: stopped\n"), "{log}");
    for entry in fs::read_dir(home.state()).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        assert!(
            !bytes
                .windows(CANARY.len())
                .any(|window| window == CANARY.as_bytes())
        );
    }
}

#[test]
fn slack_requires_private_state_before_listening() {
    let peer = HttpPeer::start(1);
    let home = Home::default();
    let config = home.configure(peer.port, |c| {
        c.lines()
            .filter(|line| !line.starts_with("state ="))
            .collect::<Vec<_>>()
            .join("\n")
    });
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(log.contains("missing setting `state`"), "{log}");
    assert!(!home.socket().exists(), "{log}");

    fs::set_permissions(home.state(), fs::Permissions::from_mode(0o750)).unwrap();
    let config = home.configure(peer.port, |c| c);
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(
        log.contains("use the state directory (it must be yours, mode 700)"),
        "{log}"
    );
    assert!(!home.socket().exists(), "{log}");
    assert!(peer.seen("/api/apps.connections.open").is_empty());
}

#[test]
fn an_unusable_conversation_store_is_reported_before_an_occupied_control_socket() {
    let peer = HttpPeer::start(1);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let _listener = UnixListener::bind(home.socket()).unwrap();
    drop(SqliteConversationStore::open(&home.state()).unwrap());
    let set_version = |version| {
        let db = Connection::open(home.state().join("conversations.sqlite")).unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
    };
    let schema_error = "stored schema version 42 is not supported (this build reads 2)";
    let socket_error = "hex-server: control socket";

    set_version(42);
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(log.contains(schema_error), "{log}");
    assert!(!log.contains(socket_error), "{log}");
    assert!(!log.contains("connecting over Socket Mode"), "{log}");
    assert!(peer.seen("/api/apps.connections.open").is_empty());

    set_version(2);
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(
        log.contains(socket_error) && log.contains("refusing to replace it"),
        "{log}"
    );
    assert!(!log.contains(schema_error), "{log}");
    assert!(peer.seen("/api/apps.connections.open").is_empty());
}

#[test]
fn the_mailbox_ca_file_cannot_release_the_live_conversation_store_lock() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let state = home.state();
    let pem = include_str!("fixtures/tls/ca.pem");
    let ts = MessageTs::parse("1.1").unwrap();
    let request = ChatRequest {
        conversation: Conversation {
            adapter: ADAPTER,
            workspace: ChatId::parse(TEAM).unwrap(),
            channel: ChatId::parse(DM).unwrap(),
            root: ts.clone(),
        },
        ts,
        text: MessageText::parse(&format!("\n{pem}\n")).unwrap(),
    };
    assert!(
        SqliteConversationStore::open(&state)
            .unwrap()
            .accept(&request)
            .unwrap()
    );

    let password = home.dir.path().join("password");
    fs::write(&password, "test-password\n").unwrap();
    fs::set_permissions(&password, fs::Permissions::from_mode(0o600)).unwrap();
    let mailbox = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = mailbox.local_addr().unwrap().port();
    let ca = state.join("conversations.sqlite");
    let config = home.configure(peer.port, |c| {
        format!(
            "{c}\n[mailbox]\nhost = \"127.0.0.1\"\nport = {port}\nuser = \"test\"\n\
             password_file = \"{}\"\nca_file = \"{}\"\ncategory = \"ER\"\n",
            password.display(),
            ca.display(),
        )
    });
    let _service = home.spawn(&config, &TOKENS);
    let _slack = ws.next();
    assert!(status(&home.socket()).starts_with("status running"));

    let error = SqliteConversationStore::open(&state).err();
    assert!(status(&home.socket()).starts_with("status running"));
    assert!(matches!(error, Some(LedgerError::InUse)), "{error:?}");
}

fn wait_for_closed_answer(home: &Home) {
    let path = home.state().join("conversations.sqlite");
    let journal = path.with_extension("sqlite-journal");
    let database = format!("file:{}?immutable=1", path.display());
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        // The live service holds an exclusive lock. Read the stable row without taking a lock,
        // and require SQLite's rollback-journal commit marker after seeing the closed row.
        let db = Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .unwrap();
        let state = db.query_row("SELECT state FROM messages", [], |row| {
            row.get::<_, String>(0)
        });
        let committed = match File::open(&journal) {
            Ok(journal) => {
                let mut header = [0; 28];
                journal.read_at(&mut header, 0).is_ok() && header == [0; 28]
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => panic!("{error}"),
        };
        if state.is_ok_and(|state| state == "closed") && committed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the answer did not close durably"
        );
        sleep(Duration::from_millis(10));
    }
}

#[test]
fn history_and_deduplication_survive_restart_and_stay_scoped_to_workspace_and_channel() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let root = "200.000100";

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-1 original", root, None);
    peer.wait_for("/api/chat.postMessage", 1);
    wait_for_closed_answer(&home);
    service.kill();

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-1 original", root, None);
    slack.sent -= 1; // Redeliver the exact same envelope.
    slack.dm(USER, "QUESTION-1 original", root, None);
    slack.event(
        TEAM,
        json!({
            "type": "message", "subtype": "message_changed", "channel": DM, "channel_type": "im",
            "message": {"user": USER, "ts": root, "text": format!("{CANARY} edited")}
        }),
    );
    slack.dm(
        USER,
        &format!("{CANARY} replacement"),
        root,
        Some("199.000100"),
    );
    slack.dm(USER, "QUESTION-2 after restart", "200.000200", Some(root));
    peer.wait_for("/api/chat.postMessage", 2);
    slack.dm(USER, "QUESTION-3 after restart", "200.000300", Some(root));
    let posts = peer.wait_for("/api/chat.postMessage", 3);
    service.kill();
    assert_eq!(posts[1].body["thread_ts"], root);
    assert!(
        posts[1].body["text"]
            .as_str()
            .unwrap()
            .starts_with("ANSWER-2 ")
    );
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 3);
    assert_eq!(
        asked[1].body["messages"],
        json!([
            {"role": "user", "content": "QUESTION-1 original"},
            {"role": "assistant", "content": [{"type":"text","text":"ANSWER-1 from the model: <!here> & co"}]},
            {"role": "user", "content": "QUESTION-2 after restart"},
        ])
    );
    assert_eq!(
        asked[2].body["messages"],
        json!([
            {"role": "user", "content": "QUESTION-1 original"},
            {"role": "assistant", "content": [{"type":"text","text":"ANSWER-1 from the model: <!here> & co"}]},
            {"role": "user", "content": "QUESTION-2 after restart"},
            {"role": "assistant", "content": [{"type":"text","text":"ANSWER-2 from the model: <!here> & co"}]},
            {"role": "user", "content": "QUESTION-3 after restart"},
        ])
    );
    assert_eq!(peer.seen("/api/assistant.threads.setStatus").len(), 3);
    let log = home.stderr();
    assert_clean(&log);
    let duplicate = "hex-server: assistant: duplicate message ignored";
    assert_eq!(
        log.lines().filter(|line| *line == duplicate).count(),
        3,
        "{log}"
    );
    assert!(
        log.contains("event ignored: an edit, deletion or system message"),
        "{log}"
    );

    for (count, team) in [(4, TEAM), (5, "T0OTHER")] {
        let channel = "D0OTHER";
        let config = home.configure(peer.port, |c| c.replace(DM, channel).replace(TEAM, team));
        let service = home.spawn(&config, &TOKENS);
        let mut slack = ws.next();
        slack.event(
            team,
            json!({
                "type": "message", "user": USER, "ts": root, "channel": channel,
                "channel_type": "im", "text": "QUESTION-1 new scope",
            }),
        );
        let posts = peer.wait_for("/api/chat.postMessage", count);
        service.kill();
        assert_eq!(posts[count - 1].body["channel"], channel);
        assert!(
            posts[count - 1].body["text"]
                .as_str()
                .unwrap()
                .starts_with(&format!("ANSWER-{count} "))
        );
        assert_eq!(
            peer.seen("/v1/messages")[count - 1].body["messages"],
            json!([
                {"role": "user", "content": "QUESTION-1 new scope"},
            ])
        );
        assert_clean(&home.stderr());
    }
}

fn seed_pending_questions(home: &Home, questions: &[(&str, &str, &str)]) -> Connection {
    let store = SqliteConversationStore::open(&home.state()).unwrap();
    for &(root, ts, question) in questions {
        assert!(
            store
                .accept(&ChatRequest {
                    ts: MessageTs::parse(ts).unwrap(),
                    conversation: Conversation {
                        adapter: ADAPTER,
                        workspace: ChatId::parse(TEAM).unwrap(),
                        channel: ChatId::parse(DM).unwrap(),
                        root: MessageTs::parse(root).unwrap(),
                    },
                    text: MessageText::parse(question).unwrap(),
                })
                .unwrap()
        );
    }
    drop(store);
    Connection::open(home.state().join("conversations.sqlite")).unwrap()
}

#[test]
fn a_damaged_conversation_is_reported_once_and_does_not_delay_other_work() {
    damaged_conversation(Damage::Root);
}

#[test]
fn each_damaged_thread_head_is_reported_once_without_reporting_its_sibling() {
    let posts = "/api/chat.postMessage";
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let db = seed_pending_questions(
        &home,
        &[
            ("1.1", "1.1", "QUESTION-damaged one"),
            ("1.1", "1.2", "QUESTION-blocked one"),
            ("2.1", "2.1", "QUESTION-damaged two"),
            ("2.1", "2.2", "QUESTION-blocked two"),
            ("3.1", "3.1", "QUESTION-healthy"),
        ],
    );
    db.execute(
        "UPDATE conversations SET root = 'bad' WHERE root IN ('1.1', '2.1')",
        [],
    )
    .unwrap();
    drop(db);

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    assert_eq!(
        peer.wait_for(posts, 1)[0].body,
        json!({"channel": DM, "thread_ts": "3.1", "text": "ANSWER-1 from the model: &lt;!here&gt; &amp; co"})
    );
    slack.dm(USER, "QUESTION-arrived later", "3.2", Some("3.1"));
    assert_eq!(
        peer.wait_for(posts, 2)[1].body,
        json!({"channel": DM, "thread_ts": "3.1", "text": "ANSWER-2 from the model: &lt;!here&gt; &amp; co"})
    );
    service.stop();

    let log = home.stderr();
    assert_clean(&log);
    let skipped: Vec<_> = log
        .lines()
        .filter(|line| line.contains("skipping message at position"))
        .collect();
    assert_eq!(
        skipped,
        [
            "hex-server: assistant: skipping message at position 1: stored conversation root is invalid",
            "hex-server: assistant: skipping message at position 3: stored conversation root is invalid",
        ],
        "{log}"
    );
}

#[test]
fn a_missing_parent_is_reported_once_and_refuses_new_questions_until_repaired() {
    damaged_conversation(Damage::MissingParent);
}

#[test]
fn a_wrong_conversation_key_is_reported_once_and_refuses_new_questions_until_repaired() {
    damaged_conversation(Damage::ConversationKey);
}

#[test]
fn an_invalid_pending_message_id_blocks_only_its_conversation() {
    damaged_conversation(Damage::MessageId);
}

#[derive(Clone, Copy)]
enum Damage {
    Root,
    MissingParent,
    ConversationKey,
    MessageId,
}

fn damaged_conversation(damage: Damage) {
    let refuses_questions = matches!(damage, Damage::MissingParent | Damage::ConversationKey);
    let posts = "/api/chat.postMessage";
    let ws = WsPeer::start();
    let peer = HttpPeer::scripted(ws.port, move |request| {
        (refuses_questions && request.path == posts && request.body["text"] == FAILURE_REPLY)
            .then(|| (200, json!({"ok":false, "error":"channel_not_found"})))
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let db = seed_pending_questions(
        &home,
        &[
            ("1.1", "1.1", "QUESTION-damaged"),
            ("1.1", "1.2", "QUESTION-blocked sibling"),
            ("2.1", "2.1", "QUESTION-healthy"),
        ],
    );
    let key: Vec<u8> = db
        .query_row(
            "SELECT id FROM conversations WHERE root = '1.1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let original_message_id: Vec<u8> = db
        .query_row("SELECT id FROM messages WHERE position = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let move_key = |from: &[u8], to: &[u8]| {
        let tx = db.unchecked_transaction().unwrap();
        tx.pragma_update(None, "defer_foreign_keys", true).unwrap();
        assert_eq!(
            tx.execute("UPDATE conversations SET id = ?1 WHERE id = ?2", (to, from))
                .unwrap(),
            1
        );
        assert_eq!(
            tx.execute(
                "UPDATE messages SET conversation = ?1 WHERE conversation = ?2",
                (to, from)
            )
            .unwrap(),
            2
        );
        tx.commit().unwrap();
    };
    match damage {
        Damage::ConversationKey => move_key(&key, &[0; 16]),
        Damage::MissingParent => {
            db.pragma_update(None, "foreign_keys", false).unwrap();
            db.execute(
                "UPDATE conversations SET id = zeroblob(16) WHERE id = ?1",
                [&key],
            )
            .unwrap();
        }
        Damage::Root => {
            db.execute(
                "UPDATE conversations SET root = ?1 WHERE id = ?2",
                (CANARY, &key),
            )
            .unwrap();
        }
        Damage::MessageId => {
            db.execute(
                "UPDATE messages SET id = zeroblob(16) WHERE position = 1",
                [],
            )
            .unwrap();
        }
    }
    let damaged_rows = || {
        db.query_row(
            "SELECT
                (SELECT json_group_array(json_array(hex(id), adapter, workspace, channel, root)
                                         ORDER BY id)
                 FROM conversations WHERE id = ?1 OR id = zeroblob(16) OR root = '1.1'),
                (SELECT json_group_array(json_array(position, hex(id), hex(conversation),
                                                   question, state, attempts, failed)
                                         ORDER BY position)
                 FROM messages WHERE position = 1 OR conversation IN (?1, zeroblob(16)))",
            [&key],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .unwrap()
    };
    let before = damaged_rows();
    let prompt = Duration::from_secs(4);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    assert_eq!(
        peer.wait_for_within(posts, 1, prompt)[0].body["thread_ts"],
        "2.1"
    );
    let mut sent = 1;
    if refuses_questions {
        slack.dm(USER, "QUESTION-refused", "1.3", Some("1.1"));
        sent += 1;
        let replies = peer.wait_for_within(posts, sent, prompt);
        assert_eq!(replies[sent - 1].body["thread_ts"], "1.1");
        assert_eq!(replies[sent - 1].body["text"], FAILURE_REPLY);
    }
    slack.dm(USER, "QUESTION-arrived later", "3.1", None);
    sent += 1;
    assert_eq!(
        peer.wait_for_within(posts, sent, prompt)[sent - 1].body["thread_ts"],
        "3.1"
    );
    service.stop();
    assert_eq!(peer.seen(posts).len(), sent);
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].body["messages"][0]["content"], "QUESTION-healthy");
    assert_eq!(
        asked[1].body["messages"][0]["content"],
        "QUESTION-arrived later"
    );
    let log = home.stderr();
    assert_clean(&log);
    let field = match damage {
        Damage::Root => "conversation root",
        Damage::MissingParent => "missing conversation",
        Damage::ConversationKey => "conversation id",
        Damage::MessageId => "message id",
    };
    let skipped: Vec<_> = log
        .lines()
        .filter(|line| line.contains("skipping message at position"))
        .collect();
    assert_eq!(
        skipped,
        [format!(
            "hex-server: assistant: skipping message at position 1: stored {field} is invalid"
        )],
        "{log}"
    );
    assert_eq!(
        log.matches("acceptance apology not posted: channel refused the call: channel_not_found")
            .count(),
        usize::from(refuses_questions),
        "{log}"
    );
    assert_eq!(damaged_rows(), before);

    let repair = |sql: &str, id: &[u8]| assert_eq!(db.execute(sql, [id]).unwrap(), 1);
    match damage {
        Damage::ConversationKey => move_key(&[0; 16], &key),
        Damage::Root => repair("UPDATE conversations SET root = '1.1' WHERE id = ?1", &key),
        Damage::MissingParent => repair(
            "UPDATE conversations SET id = ?1 WHERE id = zeroblob(16)",
            &key,
        ),
        Damage::MessageId => repair(
            "UPDATE messages SET id = ?1 WHERE position = 1",
            &original_message_id,
        ),
    }
    drop(db);
    let service = home.spawn(&config, &TOKENS);
    let _slack = ws.next();
    let replies = peer.wait_for_within(posts, sent + 2, prompt);
    for (offset, number) in [(0, 3), (1, 4)] {
        let reply = &replies[sent + offset].body;
        assert_eq!(reply["thread_ts"], "1.1");
        assert!(
            reply["text"]
                .as_str()
                .unwrap()
                .starts_with(&format!("ANSWER-{number} "))
        );
    }
    service.stop();
    assert_eq!(peer.seen(posts).len(), sent + 2);
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 4);
    assert_eq!(
        asked[2].body["messages"],
        json!([{"role":"user","content":"QUESTION-damaged"}])
    );
    assert_eq!(
        asked[3].body["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        "QUESTION-blocked sibling"
    );
    assert_clean(&home.stderr());
}

#[test]
fn broken_history_and_broken_provider_replies_have_distinct_diagnostics() {
    let ws = WsPeer::start();
    let messages = "/v1/messages";
    let posts = "/api/chat.postMessage";
    let peer = HttpPeer::scripted(ws.port, move |request| {
        (request.path == messages && request.body.to_string().contains("QUESTION-bad reply"))
            .then(|| (200, json!({"stop_reason": "end_turn", "content": CANARY})))
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    let cases = [
        ("1.1", "1.2", "tool call without an outcome"),
        ("2.1", "2.2", "continuation is not a JSON array"),
        ("3.1", "3.2", "tool arguments are not a JSON object"),
    ];
    for (index, (root, _, _)) in cases.iter().enumerate() {
        slack.dm(USER, "QUESTION-answer first", root, None);
        let replies = peer.wait_for(posts, index + 1);
        assert_eq!(replies[index].body["thread_ts"], *root);
        assert_ne!(replies[index].body["text"], FAILURE_REPLY);
    }
    service.stop();
    assert_clean(&home.stderr());

    let db = Connection::open(home.state().join("conversations.sqlite")).unwrap();
    for (position, arguments, kind, outcome) in [
        (1, json!({"private": CANARY}), None, None),
        (3, json!([CANARY]), Some("succeeded"), Some(CANARY)),
    ] {
        assert_eq!(
            db.execute(
                "UPDATE turns SET kind = 'tools', format = NULL, continuation = NULL
                 WHERE message = (SELECT id FROM messages WHERE position = ?1 AND state = 'closed')",
                [position],
            )
            .unwrap(),
            1
        );
        assert_eq!(
            db.execute(
                "INSERT INTO calls (message, turn, position, provider_id, name, arguments, outcome_kind, outcome)
                 SELECT id, 0, 0, 'p', 'verify', ?2, ?3, ?4 FROM messages WHERE position = ?1",
                rusqlite::params![position, arguments.to_string(), kind, outcome],
            )
            .unwrap(),
            1
        );
    }
    assert_eq!(
        db.execute(
            "UPDATE turns SET continuation = ?1 WHERE format IS NOT NULL
             AND message = (SELECT id FROM messages WHERE position = 2 AND state = 'closed')",
            [format!("[\"{CANARY}\"")],
        )
        .unwrap(),
        1
    );
    drop(db);

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    let mut sent = cases.len();
    let mut expected = Vec::new();
    let assert_terminal = |expected: &[String]| {
        let log = home.stderr();
        assert_clean(&log);
        assert_eq!(
            log.lines()
                .filter(|line| line.contains("terminal:"))
                .collect::<Vec<_>>(),
            expected,
            "{log}"
        );
    };
    for (root, reply, cause) in cases {
        slack.dm(USER, "QUESTION-broken history", reply, Some(root));
        sent += 1;
        assert_eq!(
            peer.wait_for(posts, sent)[sent - 1].body,
            json!({"channel": DM, "thread_ts": root, "text": FAILURE_REPLY})
        );
        assert_eq!(peer.seen(messages).len(), cases.len());
        expected.push(format!(
            "hex-server: assistant: terminal: no answer: recorded conversation cannot be sent to the model: {cause}"
        ));
        assert_terminal(&expected);
    }

    slack.dm(USER, "QUESTION-bad reply", "4.1", None);
    sent += 1;
    assert_eq!(
        peer.wait_for(posts, sent)[sent - 1].body,
        json!({"channel": DM, "thread_ts": "4.1", "text": FAILURE_REPLY})
    );
    service.stop();
    assert_eq!(peer.seen(messages).len(), cases.len() + 1);
    assert_eq!(peer.seen(posts).len(), sent);
    expected.push(
        "hex-server: assistant: terminal: no answer: model response is not a valid answer".into(),
    );
    assert_terminal(&expected);
}

#[test]
fn refused_answers_and_apologies_are_reported_and_release_their_conversations() {
    let ws = WsPeer::start();
    let messages = "/v1/messages";
    let posts = "/api/chat.postMessage";
    let peer = HttpPeer::scripted(ws.port, move |request| {
        if request.path == messages {
            let history = request.body["messages"].as_array().unwrap();
            return (history.last().unwrap()["content"] == "QUESTION-refuse answer")
                .then(|| (200, json!({"stop_reason": "refusal", "content": []})));
        }
        let text = request.body["text"].as_str().unwrap_or_default();
        (request.path == posts && (text.starts_with("ANSWER-1 ") || text == FAILURE_REPLY))
            .then(|| (200, json!({"ok": false, "error": CANARY})))
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let failed = "hex-server: assistant: terminal: reply posting unconfirmed: channel failed the call: unknown";
    let succeeded = "hex-server: assistant: reply posted";
    for (root, question, rejected, followup, answer) in [
        (
            "1.1",
            "QUESTION-post answer",
            "ANSWER-1 from the model: &lt;!here&gt; &amp; co",
            "1.2",
            "ANSWER-2 from the model: &lt;!here&gt; &amp; co",
        ),
        (
            "2.1",
            "QUESTION-refuse answer",
            FAILURE_REPLY,
            "2.2",
            "ANSWER-3 from the model: &lt;!here&gt; &amp; co",
        ),
    ] {
        let sent = peer.seen(posts).len();
        let service = home.spawn(&config, &TOKENS);
        let mut slack = ws.next();
        slack.dm(USER, question, root, None);
        assert_eq!(
            peer.wait_for(posts, sent + 1)[sent].body,
            json!({"channel": DM, "thread_ts": root, "text": rejected})
        );

        slack.dm(USER, "QUESTION-follow up", followup, Some(root));
        assert_eq!(
            peer.wait_for(posts, sent + 2)[sent + 1].body,
            json!({"channel": DM, "thread_ts": root, "text": answer})
        );
        service.stop();
        assert_eq!(peer.seen(posts).len(), sent + 2);
        let log = home.stderr();
        assert_clean(&log);
        assert_eq!(
            log.lines()
                .filter(|line| *line == failed || *line == succeeded)
                .collect::<Vec<_>>(),
            [failed, succeeded]
        );
    }
    assert_eq!(peer.seen(messages).len(), 4);
}

#[test]
fn exhausted_work_does_not_post_during_a_storage_outage_across_restarts() {
    struct RestoreStateMode<'a>(&'a Path);
    impl Drop for RestoreStateMode<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o700));
        }
    }

    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let db = seed_pending_questions(&home, &[("1.1", "1.1", "QUESTION-exhausted")]);
    db.execute("UPDATE messages SET attempts = 4", []).unwrap();
    let progress = || {
        db.query_row("SELECT state, failed, attempts FROM messages", [], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, bool>(1)?,
                row.get::<_, u32>(2)?,
            ))
        })
        .unwrap()
    };
    let state = home.state();
    let mode = RestoreStateMode(&state);
    fs::set_permissions(&state, fs::Permissions::from_mode(0o500)).unwrap();
    let posts = "/api/chat.postMessage";
    for generation in 0..2 {
        let service = home.spawn(&config, &TOKENS);
        let _slack = ws.next();
        let deadline = Instant::now() + Duration::from_secs(if generation == 0 { 53 } else { 18 });
        let terminal =
            "terminal: conversation storage failed: cannot record a chat failure: read-only";
        loop {
            let log = home.stderr();
            // The first generation proves the repair wait sends nothing; the second proves
            // restart still cannot record the failure, without waiting another 30 seconds.
            if let Some((_, repair)) = log.split_once(terminal)
                && (generation == 1 || repair.contains("cannot record a chat failure"))
            {
                break;
            }
            assert!(Instant::now() < deadline, "{log}");
            sleep(Duration::from_millis(10));
        }
        service.stop();
        assert!(peer.seen(posts).is_empty(), "{}", home.stderr());
        assert_eq!(progress(), ("working".into(), false, 4));
        assert_clean(&home.stderr());
    }

    drop(mode);
    let service = home.spawn(&config, &TOKENS);
    let _slack = ws.next();
    let sent = peer.wait_for_within(posts, 1, Duration::from_secs(4));
    assert_eq!(sent[0].body["thread_ts"], "1.1");
    assert_eq!(sent[0].body["text"], FAILURE_REPLY);
    service.stop();
    assert_eq!(peer.seen(posts).len(), 1);
    assert!(peer.seen("/v1/messages").is_empty());
    assert_eq!(progress(), ("closed".into(), true, 0));
    assert_clean(&home.stderr());
}

#[test]
fn a_question_interrupted_in_the_model_resumes_without_redelivery() {
    let ws = WsPeer::start();
    let unavailable = Arc::new(AtomicBool::new(false));
    let outage = unavailable.clone();
    let (refused, refusal) = mpsc::channel();
    let peer = HttpPeer::scripted(ws.port, move |request| {
        if request.path == "/api/apps.connections.open" && outage.load(Ordering::Relaxed) {
            refused.send(()).unwrap();
            return Some((503, json!({})));
        }
        None
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let root = "200.000100";

    peer.set(Typing::Unsupported, Model::Stalled);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-1 interrupted", root, None);
    peer.wait_for("/v1/messages", 1);
    service.kill();
    unavailable.store(true, Ordering::Relaxed);
    assert!(peer.seen("/api/chat.postMessage").is_empty());
    peer.set(Typing::Unsupported, Model::Answers);

    let service = home.spawn(&config, &TOKENS);
    refusal
        .recv_timeout(Duration::from_secs(3))
        .expect("restart must attempt and be refused Socket Mode");
    let posts = peer.wait_for_within("/api/chat.postMessage", 1, Duration::from_secs(5));
    assert_eq!(posts[0].body["thread_ts"], root);
    wait_for_closed_answer(&home);
    assert_eq!(peer.seen("/api/chat.postMessage").len(), 1);
    unavailable.store(false, Ordering::Relaxed);

    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-1 interrupted", root, None);
    slack.dm(USER, "QUESTION-2 follow-up", "200.000200", Some(root));
    peer.wait_for("/api/chat.postMessage", 2);
    service.stop();
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 3);
    assert_eq!(peer.seen("/api/assistant.threads.setStatus").len(), 3);
    assert_eq!(asked[0].body, asked[1].body);
    assert!(
        asked[2].body["messages"][1]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("ANSWER-")
    );
    assert_eq!(
        asked[2].body["messages"][2],
        json!({"role": "user", "content": "QUESTION-2 follow-up"})
    );
    assert_clean(&home.stderr());
}

#[test]
fn stalled_conversation_does_not_block_another_and_keeps_its_messages_in_order() {
    let ws = WsPeer::start();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let held = gate.clone();
    let (release_result, released) = mpsc::channel();
    let peer = HttpPeer::scripted(ws.port, move |request| {
        if request.path == "/v1/messages"
            && request.body["messages"]
                == json!([
                    {"role":"user","content":"QUESTION-held"}
                ])
        {
            let (released, ready) = &*held;
            let (_released, wait) = ready
                .wait_timeout_while(released.lock().unwrap(), Duration::from_secs(8), |ready| {
                    !*ready
                })
                .unwrap();
            let _ = release_result.send(wait.timed_out());
        }
        None
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-held", "1.1", None);
    peer.wait_for("/v1/messages", 1);
    slack.dm(USER, "QUESTION-same thread", "1.2", Some("1.1"));
    slack.dm(USER, "QUESTION-independent", "2.1", None);
    let posts = peer.wait_for_within("/api/chat.postMessage", 1, Duration::from_secs(4));
    assert_eq!(posts[0].body["thread_ts"], "2.1");
    assert_eq!(peer.seen("/v1/messages").len(), 2);

    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    assert!(
        !released
            .recv_timeout(Duration::from_secs(10))
            .expect("held model handler must report how it resumed"),
        "held model handler timed out instead of being released"
    );
    let posts = peer.wait_for("/api/chat.postMessage", 3);
    service.stop();
    assert_eq!(
        posts
            .iter()
            .map(|post| post.body["thread_ts"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["2.1", "1.1", "1.1"]
    );
    assert_eq!(
        peer.seen("/v1/messages")[2].body["messages"],
        json!([
            {"role":"user","content":"QUESTION-held"},
            {"role":"assistant","content":[{"type":"text","text":"ANSWER-2 from the model: <!here> & co"}]},
            {"role":"user","content":"QUESTION-same thread"},
        ])
    );
    assert_clean(&home.stderr());
}

#[test]
fn pending_work_stays_unchanged_under_a_different_main_channel() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let root = MessageTs::parse("1.1").unwrap();
    let request = ChatRequest {
        conversation: Conversation {
            adapter: ADAPTER,
            workspace: ChatId::parse(TEAM).unwrap(),
            channel: ChatId::parse(DM).unwrap(),
            root: root.clone(),
        },
        ts: root,
        text: MessageText::parse("QUESTION-old scope").unwrap(),
    };
    peer.set(Typing::Unsupported, Model::Stalled);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, request.text.as_str(), request.ts.as_str(), None);
    peer.wait_for("/v1/messages", 1);
    service.kill();
    let before = SqliteConversationStore::open(&home.state())
        .unwrap()
        .load(request.id())
        .unwrap();
    peer.set(Typing::Unsupported, Model::Answers);

    let config = home.configure(peer.port, |c| c.replace(DM, "D0OTHER"));
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.event(
        TEAM,
        json!({
            "type":"message","channel":"D0OTHER","channel_type":"im","user":USER,
            "text":"QUESTION-new scope","ts":"2.1",
        }),
    );
    let posts = peer.wait_for("/api/chat.postMessage", 1);
    service.stop();
    assert_eq!(posts[0].body["channel"], "D0OTHER");
    assert_eq!(peer.seen("/api/chat.postMessage").len(), 1);
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 2);
    assert_eq!(
        asked[1].body["messages"],
        json!([{"role":"user","content":"QUESTION-new scope"}])
    );
    let after = SqliteConversationStore::open(&home.state())
        .unwrap()
        .load(request.id())
        .unwrap();
    assert_eq!(before, after);
    assert_clean(&home.stderr());
}

#[test]
fn transient_failure_recovers_and_an_exhausted_message_releases_its_conversation() {
    let ws = WsPeer::start();
    let transient = std::sync::atomic::AtomicBool::new(true);
    let peer = HttpPeer::scripted(ws.port, move |request| {
        if request.path != "/v1/messages" {
            return None;
        }
        let messages = request.body["messages"].as_array().unwrap();
        match messages.last().unwrap()["content"].as_str() {
            Some("QUESTION-exhausted") => Some((503, json!({"error":{"message":CANARY}}))),
            Some("QUESTION-transient")
                if transient.swap(false, std::sync::atomic::Ordering::Relaxed) =>
            {
                Some((503, json!({"error":{"message":CANARY}})))
            }
            _ => None,
        }
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-exhausted", "1.1", None);
    slack.dm(USER, "QUESTION-follow-up", "1.2", Some("1.1"));
    slack.dm(USER, "QUESTION-transient", "2.1", None);
    let posts = peer.wait_for("/api/chat.postMessage", 3);
    service.stop();
    assert_eq!(posts[0].body["thread_ts"], "2.1");
    assert_ne!(posts[0].body["text"], FAILURE_REPLY);
    assert_eq!(
        posts[1].body,
        json!({"channel":DM,"thread_ts":"1.1","text":FAILURE_REPLY})
    );
    assert_eq!(posts[2].body["thread_ts"], "1.1");
    assert_ne!(posts[2].body["text"], FAILURE_REPLY);
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 7);
    assert_eq!(
        asked.last().unwrap().body["messages"],
        json!([
            {"role":"user","content":"QUESTION-exhausted"}, {"role":"user","content":"QUESTION-follow-up"},
        ])
    );
    let log = home.stderr();
    assert_clean(&log);
    let retry = "hex-server: assistant: retrying: no answer: model provider unavailable (HTTP 503)";
    let terminal =
        "hex-server: assistant: terminal: no answer: model provider unavailable (HTTP 503)";
    assert_eq!(log.lines().filter(|line| *line == retry).count(), 4);
    assert_eq!(log.lines().filter(|line| *line == terminal).count(), 1);
    println!("{retry}\n{terminal}");
}

fn damage_freelist(home: &Home) {
    drop(SqliteConversationStore::open(&home.state()).unwrap());
    // Offset 36 is SQLite's freelist page count. A long value needs an overflow page.
    File::options()
        .write(true)
        .open(home.state().join("conversations.sqlite"))
        .unwrap()
        .write_all_at(&u32::MAX.to_be_bytes(), 36)
        .unwrap();
}

#[test]
fn held_apology_or_answer_does_not_delay_another_conversation() {
    for accept_fails in [true, false] {
        let ws = WsPeer::start();
        let (release, released) = mpsc::channel();
        let released = Mutex::new(released);
        let (hold_result, held) = mpsc::channel();
        let peer = HttpPeer::scripted(ws.port, move |request| {
            if request.path == "/api/chat.postMessage" && request.body["thread_ts"] == "1.1" {
                let result = released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(8));
                let _ = hold_result.send(result);
                if accept_fails {
                    return Some((200, json!({"ok":false,"error":"internal_error"})));
                }
            }
            None
        });
        let home = Home::default();
        let config = home.configure(peer.port, |c| c);
        if accept_fails {
            damage_freelist(&home);
        }
        let service = home.spawn(&config, &TOKENS);
        let mut slack = ws.next();
        let first = if accept_fails {
            "x".repeat(8192)
        } else {
            "short".into()
        };
        slack.dm(USER, &format!("QUESTION-{first}"), "1.1", None);
        peer.wait_for("/api/chat.postMessage", 1);
        slack.dm(USER, "QUESTION-independent", "2.1", None);
        let posts = peer.wait_for_within("/api/chat.postMessage", 2, Duration::from_secs(4));
        assert_eq!(posts[1].body["thread_ts"], "2.1");
        release.send(()).unwrap();
        held.recv_timeout(Duration::from_secs(10))
            .expect("held post handler must report how it resumed")
            .unwrap_or_else(|e| {
                panic!("held post must be deliberately released (accept_fails={accept_fails}): {e}")
            });
        service.stop();
        assert_eq!(peer.seen("/api/chat.postMessage").len(), 2);
        assert_eq!(peer.seen("/api/apps.connections.open").len(), 1);
        assert_eq!(
            peer.seen("/v1/messages").len(),
            if accept_fails { 1 } else { 2 }
        );
        assert_eq!(posts[0].body["text"] == FAILURE_REPLY, accept_fails);
        let log = home.stderr();
        assert_clean(&log);
        assert_eq!(
            log.matches(
                "acceptance apology posting unconfirmed: channel failed the call: internal_error",
            )
            .count(),
            usize::from(accept_fails),
            "{log}"
        );
    }
}

#[test]
fn events_without_an_envelope_id_are_ignored_before_acceptance() {
    for (accept_fails, envelope_id) in [
        (false, None),
        (true, None),
        (false, Some(Value::Null)),
        (false, Some(json!(""))),
        (true, Some(json!(""))),
    ] {
        let ws = WsPeer::start();
        let (post, posted) = mpsc::channel();
        let peer = HttpPeer::scripted(ws.port, move |request| {
            if request.path == "/api/chat.postMessage" && request.body["thread_ts"] == "2.1" {
                let _ = post.send(());
            }
            None
        });
        let home = Home::default();
        let config = home.configure(peer.port, |c| c);
        let suffix = if accept_fails {
            damage_freelist(&home);
            "x".repeat(8192)
        } else {
            String::new()
        };
        let valid = format!("QUESTION-valid{suffix}");
        let service = home.spawn(&config, &TOKENS);
        let mut slack = ws.next();
        let mut envelope = json!({
            "type":"events_api",
            "payload":{
                "type":"event_callback", "team_id":TEAM,
                "event":{
                    "type":"message", "channel":DM, "channel_type":"im", "user":USER,
                    "text":format!("QUESTION-ignored{suffix}"), "ts":"1.1", "event_ts":"1.1",
                },
            },
        });
        if let Some(id) = envelope_id {
            envelope["envelope_id"] = id;
        }
        slack
            .socket
            .send(Message::text(envelope.to_string()))
            .unwrap();
        slack.dm(USER, &valid, "2.1", None);
        posted.recv_timeout(Duration::from_secs(8)).unwrap();
        service.stop();

        let posts = peer.seen("/api/chat.postMessage");
        let asked = peer.seen("/v1/messages");
        if accept_fails {
            assert!(asked.is_empty());
            assert_eq!(
                posts.iter().map(|post| &post.body).collect::<Vec<_>>(),
                [&json!({"channel":DM,"thread_ts":"2.1","text":FAILURE_REPLY})]
            );
        } else {
            assert_eq!(
                asked.len(),
                1,
                "only the acknowledged question can reach the model"
            );
            assert_eq!(
                asked[0].body["messages"],
                json!([{"role":"user","content":valid}])
            );
            assert_eq!(posts.len(), 1);
            assert_eq!(posts[0].body["thread_ts"], "2.1");
            let db = Connection::open_with_flags(
                home.state().join("conversations.sqlite"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            for table in ["conversations", "messages"] {
                let rows: u32 = db
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(rows, 1, "rows in {table}");
            }
        }
        let log = home.stderr();
        assert_clean(&log);
        let connection = "hex-server: slack: connecting over Socket Mode";
        let ignored = "hex-server: slack: event without an envelope ID ignored";
        let damaged =
            "hex-server: slack: conversation acceptance failed: cannot record a question: damaged";
        let slack_lines: Vec<_> = log
            .lines()
            .filter(|line| line.starts_with("hex-server: slack:"))
            .collect();
        let expected = if accept_fails {
            &[connection, ignored, damaged][..]
        } else {
            &[connection, ignored][..]
        };
        assert_eq!(slack_lines, expected);
    }
}

#[test]
fn queued_apologies_do_not_delay_acknowledgements_and_drain_on_shutdown() {
    let ws = WsPeer::start();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    let peer = HttpPeer::scripted(ws.port, move |request| {
        if request.path == "/api/chat.postMessage" && request.body["thread_ts"] == "1.1" {
            let _ = released.lock().unwrap().recv();
        }
        None
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    damage_freelist(&home);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    let long = format!("QUESTION-{}", "x".repeat(8192));
    slack.dm(USER, &long, "1.1", None);
    peer.wait_for("/api/chat.postMessage", 1);
    for root in ["2.1", "3.1", "4.1", "5.1", "6.1"] {
        slack.dm(USER, &long, root, None);
    }
    assert_eq!(slack.sent, 6);
    // This ACK cannot arrive until the receiver finishes handling the sixth question.
    slack.send("ignored", json!({}));
    service.terminate();
    assert!(matches!(
        slack.socket.read().unwrap(),
        tungstenite::Message::Close(_)
    ));
    let posts = peer.seen("/api/chat.postMessage");
    let roots: Vec<_> = posts
        .iter()
        .map(|post| post.body["thread_ts"].as_str().unwrap())
        .collect();
    assert_eq!(roots, ["1.1"], "posts before release");
    release.send(()).unwrap();
    assert_eq!(service.exit_code(), Some(0));
    let log = home.stderr();
    assert!(
        !log.contains("acceptance apology") && !log.contains("acceptance apologies"),
        "{log}"
    );
    let posts = peer.seen("/api/chat.postMessage");
    let mut roots = posts
        .iter()
        .map(|post| {
            assert_eq!(post.body["text"], FAILURE_REPLY);
            post.body["thread_ts"].as_str().unwrap()
        })
        .collect::<Vec<_>>();
    roots.sort_unstable();
    assert_eq!(roots, ["1.1", "2.1", "3.1", "4.1", "5.1", "6.1"]);
    assert!(peer.seen("/v1/messages").is_empty());
}

#[test]
fn an_accept_failure_is_acknowledged_and_apologizes_once_without_asking_the_model() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    damage_freelist(&home);
    let service = home.spawn(&config, &TOKENS);
    ws.next()
        .dm(USER, &format!("QUESTION-{}", "x".repeat(8192)), "1.1", None);
    let posts = peer.wait_for("/api/chat.postMessage", 1);
    service.stop();
    assert_eq!(
        posts[0].body,
        json!({"channel":DM,"thread_ts":"1.1","text":FAILURE_REPLY})
    );
    assert_eq!(peer.seen("/api/chat.postMessage").len(), 1);
    assert!(peer.seen("/v1/messages").is_empty());
    let log = home.stderr();
    assert_clean(&log);
    let error =
        "hex-server: slack: conversation acceptance failed: cannot record a question: damaged";
    assert!(log.lines().any(|line| line == error), "{log}");
    println!("{error}");

    let db = Connection::open_with_flags(
        home.state().join("conversations.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    for table in ["conversations", "messages"] {
        let rows: u32 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "rows left in {table} after failed acceptance");
    }
}

#[test]
fn a_redelivery_with_an_unreadable_duplicate_index_is_not_acknowledged_or_apologized_for() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    let service = home.spawn(&config, &TOKENS);
    ws.next().dm(USER, "QUESTION-original", "2.1", None);
    peer.wait_for("/api/chat.postMessage", 1);
    wait_for_closed_answer(&home);
    service.stop();

    let path = home.state().join("conversations.sqlite");
    let offset = {
        let db = Connection::open(&path).unwrap();
        let root: i64 = db
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name = 'sqlite_autoindex_messages_1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let size: i64 = db
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        u64::try_from((root - 1) * size).unwrap()
    };
    // Corrupt just the index root's page type, leaving the schema and message intact.
    let file = File::options().read(true).write(true).open(path).unwrap();
    let mut original = [0];
    file.read_exact_at(&mut original, offset).unwrap();
    file.write_all_at(&[0], offset).unwrap();

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack
        .socket
        .send(Message::text(
            json!({
                "envelope_id":"redelivery", "type":"events_api",
                "payload":{
                    "type":"event_callback", "team_id":TEAM,
                    "event":{
                        "type":"message", "channel":DM, "channel_type":"im", "user":USER,
                        "text":"QUESTION-original", "ts":"2.1", "event_ts":"2.1",
                    },
                },
            })
            .to_string(),
        ))
        .unwrap();
    // `send` requires its own ACK to be the first text frame on this same connection.
    slack.send("ignored", json!({}));
    service.stop();
    assert!(matches!(slack.socket.read().unwrap(), Message::Close(_)));
    assert_eq!(peer.seen("/api/chat.postMessage").len(), 1);
    assert_eq!(peer.seen("/v1/messages").len(), 1);
    let log = home.stderr();
    assert_clean(&log);
    let diagnostic = "hex-server: slack: conversation acceptance undetermined, event not acknowledged: cannot check for a duplicate message: damaged";
    assert_eq!(
        log.lines().filter(|line| *line == diagnostic).count(),
        1,
        "{log}"
    );

    file.write_all_at(&original, offset).unwrap();
    let service = home.spawn(&config, &TOKENS);
    ws.next().dm(USER, "QUESTION-original", "2.1", None);
    service.stop();
    let log = home.stderr();
    assert!(log.contains("duplicate message ignored"), "{log}");
    assert_eq!(peer.seen("/api/chat.postMessage").len(), 1);
    assert_eq!(peer.seen("/v1/messages").len(), 1);
}

#[test]
fn a_retryable_acceptance_apology_failure_is_not_retried() {
    let ws = WsPeer::start();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(Some(released));
    let (second_post, second_posted) = std::sync::mpsc::channel();
    let peer = HttpPeer::scripted(ws.port, move |request| {
        if request.path == "/api/chat.postMessage" {
            if request.body["thread_ts"] == "1.1"
                && let Some(released) = released.lock().unwrap().take()
            {
                released.recv_timeout(Duration::from_secs(8)).unwrap();
                return Some((503, json!({})));
            }
            if request.body["thread_ts"] == "2.1" {
                second_post.send(()).unwrap();
            }
        }
        None
    });
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    damage_freelist(&home);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    let long = format!("QUESTION-{}", "x".repeat(8192));
    slack.dm(USER, &long, "1.1", None);
    peer.wait_for("/api/chat.postMessage", 1);
    slack.dm(USER, &long, "2.1", None);
    // This ACK cannot arrive until the receiver queues the second apology.
    slack.send("ignored", json!({}));
    release.send(()).unwrap();
    second_posted.recv_timeout(Duration::from_secs(15)).unwrap();
    service.stop();

    let posts: Vec<_> = peer
        .seen("/api/chat.postMessage")
        .into_iter()
        .map(|post| post.body)
        .collect();
    assert_eq!(
        posts,
        [
            json!({"channel":DM,"thread_ts":"1.1","text":FAILURE_REPLY}),
            json!({"channel":DM,"thread_ts":"2.1","text":FAILURE_REPLY}),
        ]
    );
    assert!(peer.seen("/v1/messages").is_empty());
    let log = home.stderr();
    assert_clean(&log);
    let error =
        "hex-server: slack: acceptance apology posting unconfirmed: channel answered HTTP 503";
    assert_eq!(
        log.lines().filter(|line| *line == error).count(),
        1,
        "{log}"
    );
}

#[test]
fn a_storage_failure_posts_only_the_apology_and_logs_a_safe_cause() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    peer.set(Typing::Unsupported, Model::LongAnswer);
    let home = Home::default();
    let config = home.configure(peer.port, |c| c);
    damage_freelist(&home);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(
        USER,
        "QUESTION-1 answer write will fail",
        "200.000100",
        None,
    );
    let posts = peer.wait_for("/api/chat.postMessage", 1);
    assert!(
        posts[0].body["text"] == FAILURE_REPLY,
        "expected the apology, not the unrecorded model answer"
    );
    // SAFETY: plain kill(2) on our own child's pid. Join so the diagnostic is flushed.
    assert_eq!(unsafe { libc::kill(service.pid(), libc::SIGTERM) }, 0);
    assert_eq!(service.exit_code(), Some(0));
    assert_eq!(peer.seen("/v1/messages").len(), 1);
    assert_eq!(peer.seen("/api/chat.postMessage").len(), 1);
    let log = home.stderr();
    assert_clean(&log);
    let failures: Vec<_> = log
        .lines()
        .filter(|line| line.contains("conversation storage failed"))
        .collect();
    assert_eq!(failures.len(), 4, "{log}");
    assert!(
        failures
            .iter()
            .all(|line| line.ends_with("cannot record a model turn: damaged")),
        "{log}"
    );
    println!("{}", failures.join("\n"));
}
