//! Mail walkthrough over real processes: the built `hex-server` binary accepting mail from a
//! controlled IMAP peer over TLS, with isolated persistent state, killed and restarted for
//! real. The peer records every command and keeps real folders with flags, so placement, flags
//! and the absence of copy, delete or flag changes are observed where a mailbox user sees them.
//! Durable state is read back through the intake store's public contract once the service no
//! longer holds it.

use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use hex_adapters::clock::SystemClock;
use hex_adapters::documents::{self, SqliteDocumentStore};
use hex_adapters::intake::SqliteIntakeStore;
use hex_adapters::mime::MimeEmail;
use hex_application::{
    Clock, Document, DocumentReadError, DocumentStore, DocumentStoreError, ExtractDocuments,
    IntakeStore, IntakeWork, LedgerError, PendingIntakeRow, Recorded, StoredDocument,
};
use hex_domain::{
    Category, DocumentConsumer, DocumentId, DocumentReceived, DocumentType, EventId,
    IntakeAccepted, IntakeFailure, IntakeId, IntakeState, MailDelivery, MailSource, OccurredAt,
    PartPosition, Refusal, RunId, Uid, UidValidity,
};
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use tempfile::TempDir;

#[path = "support/forwarding.rs"]
mod forwarding;
#[path = "support/slack.rs"]
mod slack;
#[path = "support/smtp.rs"]
mod smtp_peer;

const SERVER: &str = env!("CARGO_BIN_EXE_hex-server");
const USER: &str = "hex@example.test";
const PASSWORD: &str = "SENTINEL-pass-31c7";
/// In mail bodies and server texts; must never reach the service's diagnostics.
const SECRET: &str = "SENTINEL-mail-8d2a";
const VALIDITY: u32 = 3_857_529_045;
const BOUND: Duration = Duration::from_secs(15);
const ACCEPTED: &str = "hex/accepted";
const FAILED: &str = "hex/failed";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tls")
        .join(name)
}

fn server_tls(leaf: &str) -> Arc<ServerConfig> {
    let certs = CertificateDer::pem_file_iter(fixture(leaf))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(fixture("server.key")).unwrap();
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(
        ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    )
}

fn email(subject: &str, body_len: usize) -> Vec<u8> {
    let mut raw = format!(
        "From: supplier@example.test\r\nSubject: {subject}\r\nMessage-ID: <{subject}@example.test>\r\n\r\n{SECRET} "
    )
    .into_bytes();
    raw.resize(raw.len() + body_len, b'x');
    raw.extend_from_slice(b"\r\n");
    raw
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Message {
    uid: u32,
    flags: Vec<&'static str>,
    raw: Vec<u8>,
}

/// What the peer does and has seen.
#[derive(Default)]
struct State {
    /// Connections greeted.
    greeted: usize,
    /// Replaces the usual greeting.
    greeting: Option<&'static str>,
    folders: HashMap<String, Vec<Message>>,
    next_uid: u32,
    /// Every command line received, LOGIN redacted.
    commands: Vec<String>,
    /// Commands hex must never send.
    violations: Vec<String>,
    logins: usize,
    /// When each LOGIN, accepted or not, arrived.
    login_times: Vec<Instant>,
    /// LOGIN is answered with `BAD`.
    login_bad: bool,
    tls_failures: usize,
    /// Clients currently in IDLE.
    idling: usize,
    /// This many IDLEs end the connection unanswered.
    drop_idles: usize,
    /// Sent once, right after the next IDLE's continuation.
    idle_noise: Option<&'static str>,
    /// IDLE is answered with `NO`.
    refuse_idle: bool,
    /// The body fetch of this UID is never answered.
    stall_fetch: Option<u32>,
    /// This UID leaves INBOX as its body fetch arrives, as if the user deleted it meanwhile.
    vanish_on_fetch: Option<u32>,
    /// MOVEs are received but neither answered nor applied.
    hold_moves: bool,
    held_moves: Vec<u32>,
    /// This many MOVEs are refused with `NO`.
    refuse_moves: usize,
    /// Disconnect once during a MOVE, before or after it takes effect.
    drop_move: Option<DropMove>,
    /// The UIDVALIDITY `SELECT` reports.
    validity: u32,
    /// `SELECT` reports no UIDVALIDITY.
    omit_validity: bool,
    /// Raw UIDVALIDITY lines replacing the usual one for the next SELECT.
    select_validity_reply: Option<String>,
    /// The next body fetch announces a recreated INBOX with this UIDVALIDITY and raw reply.
    revalidate_on_fetch: Option<(u32, &'static str)>,
    /// Replaces INBOX after building the next size listing and appends the notice after its tag.
    recreate_after_sizes: Option<(Message, String)>,
    /// `RFC822.SIZE` reports 1 byte for the email of this UID.
    underreport: Option<u32>,
    /// Replaces the untagged FETCH lines in the size listing.
    size_listing_reply: Option<&'static str>,
    /// Replies name `SEARCH`, `FETCH` and their items and UIDVALIDITY in lower case.
    lowercase: bool,
    /// The body fetch of each UID here sends these bytes instead of the email's.
    bodies: HashMap<u32, Vec<u8>>,
    /// Body fetches send this instead of a reply, then hold the connection.
    fetch_prelude: Option<Vec<u8>>,
    /// Sent once before the next body fetch's reply.
    fetch_noise: Option<Vec<u8>>,
    /// Sent once before the next `* SEARCH` reply.
    search_noise: Option<Vec<u8>>,
    /// Delivered while the next MOVE runs, announced in its reply.
    deliver_on_move: Option<Vec<u8>>,
    /// Delivered at the next IDLE, announced before its continuation.
    deliver_before_idle: Option<Vec<u8>>,
    /// The body of this UID trickles out in small chunks.
    slow_fetch: Option<u32>,
    /// The whole reply to this UID's body fetch is one TLS record, trickled out in pieces.
    trickle_record: Option<u32>,
    /// The trickled record was sent in full.
    trickled: bool,
    /// The body fetch of this UID announces the whole email, then closes after half of it.
    cut_fetch: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DropMove {
    Before,
    After,
}

impl State {
    fn inbox(&self) -> &[Message] {
        &self.folders["INBOX"]
    }

    fn folder(&self, name: &str) -> &[Message] {
        &self.folders[name]
    }
}

/// A controlled IMAP server over TLS on a loopback port.
struct Peer {
    port: u16,
    shared: Arc<(Mutex<State>, Condvar)>,
}

impl Peer {
    fn start(capabilities: &'static str, inbox: Vec<Message>) -> Self {
        Self::start_as("server.pem", capabilities, inbox)
    }

    /// Serves `leaf` (with `server.key`) as its certificate.
    fn start_as(leaf: &str, capabilities: &'static str, inbox: Vec<Message>) -> Self {
        let tls = server_tls(leaf);
        let next_uid = inbox.iter().map(|m| m.uid).max().unwrap_or(0) + 1;
        let state = State {
            folders: [
                ("INBOX".to_owned(), inbox),
                (ACCEPTED.to_owned(), Vec::new()),
                (FAILED.to_owned(), Vec::new()),
            ]
            .into(),
            next_uid,
            validity: VALIDITY,
            ..State::default()
        };
        let shared = Arc::new((Mutex::new(state), Condvar::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepting = shared.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let shared = accepting.clone();
                let tls = tls.clone();
                thread::spawn(move || {
                    let conn = ServerConnection::new(tls).unwrap();
                    Session {
                        stream: StreamOwned::new(conn, stream),
                        buf: Vec::new(),
                        shared,
                        capabilities,
                        selected: false,
                    }
                    .run();
                });
            }
        });
        Self { port, shared }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.0.lock().unwrap()
    }

    /// Waits until `done` holds, at most [`BOUND`].
    fn wait_for(&self, what: &str, done: impl Fn(&State) -> bool) {
        let (lock, changed) = &*self.shared;
        let deadline = Instant::now() + BOUND;
        let mut state = lock.lock().unwrap();
        while !done(&state) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "timed out waiting for {what}: {:?}",
                state.commands
            );
            state = changed.wait_timeout(state, left).unwrap().0;
        }
    }

    /// Delivers a new email to INBOX, as an MTA would.
    fn deliver(&self, raw: Vec<u8>, flags: Vec<&'static str>) -> u32 {
        let uid = self.state().deliver(raw, flags);
        self.shared.1.notify_all();
        uid
    }
}

impl State {
    /// Adds an email to INBOX; returns its UID.
    fn deliver(&mut self, raw: Vec<u8>, flags: Vec<&'static str>) -> u32 {
        let uid = self.next_uid;
        self.next_uid += 1;
        self.folders
            .get_mut("INBOX")
            .unwrap()
            .push(Message { uid, flags, raw });
        uid
    }
}

struct Session {
    stream: StreamOwned<ServerConnection, TcpStream>,
    buf: Vec<u8>,
    shared: Arc<(Mutex<State>, Condvar)>,
    capabilities: &'static str,
    selected: bool,
}

/// Why a session ends.
enum End {
    Closed,
    Tls,
}

impl Session {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared.0.lock().unwrap()
    }

    fn changed(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.lock());
        self.shared.1.notify_all();
    }

    fn send(&mut self, text: &[u8]) -> Result<(), End> {
        self.stream
            .write_all(text)
            .and_then(|()| self.stream.flush())
            .map_err(|e| match e.kind() {
                io::ErrorKind::InvalidData => End::Tls,
                _ => End::Closed,
            })
    }

    /// The next line, `None` if none arrived within `wait`.
    fn line(&mut self, wait: Duration) -> Result<Option<String>, End> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(end) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8(self.buf[..end].to_vec()).unwrap();
                self.buf.drain(..end + 2);
                return Ok(Some(line));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.stream.sock.set_read_timeout(Some(left)).unwrap();
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(End::Closed),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(End::Tls),
                Err(_) => return Err(End::Closed),
            }
        }
    }

    /// Holds the connection open, unanswered, until the client goes away.
    fn hold(&mut self) -> End {
        loop {
            if let Err(end) = self.line(Duration::from_secs(1)) {
                return end;
            }
        }
    }

    fn run(mut self) {
        self.changed(|state| state.greeted += 1);
        let greeting = self
            .lock()
            .greeting
            .unwrap_or("* OK [CAPABILITY IMAP4rev1] controlled peer ready\r\n");
        let greeted = self.send(greeting.as_bytes());
        let end = match greeted.and_then(|()| self.serve()) {
            Ok(()) => End::Closed,
            Err(end) => end,
        };
        if matches!(end, End::Tls) {
            self.changed(|state| state.tls_failures += 1);
        }
    }

    fn serve(&mut self) -> Result<(), End> {
        loop {
            let Some(line) = self.line(Duration::from_secs(3600))? else {
                continue;
            };
            let (tag, command) = line.split_once(' ').unwrap_or((&line, ""));
            let tag = tag.to_owned();
            let upper = command.to_ascii_uppercase();
            let logged = if upper.starts_with("LOGIN") {
                "LOGIN <redacted>".to_owned()
            } else {
                command.to_owned()
            };
            self.changed(|state| state.commands.push(logged));
            let reply = match upper.split(' ').collect::<Vec<_>>().as_slice() {
                ["CAPABILITY"] => {
                    format!("* CAPABILITY {}\r\n{tag} OK done\r\n", self.capabilities)
                }
                ["LOGIN", ..] => {
                    self.changed(|state| state.login_times.push(Instant::now()));
                    if self.lock().login_bad {
                        format!("{tag} BAD {SECRET}\r\n")
                    } else if command == format!("LOGIN \"{USER}\" \"{PASSWORD}\"") {
                        self.changed(|state| state.logins += 1);
                        format!("{tag} OK logged in\r\n")
                    } else {
                        format!("{tag} NO [AUTHENTICATIONFAILED] {SECRET}\r\n")
                    }
                }
                ["SELECT", "INBOX"] => {
                    self.selected = true;
                    let mut state = self.lock();
                    let exists = state.inbox().len();
                    let validity = if let Some(reply) = state.select_validity_reply.take() {
                        reply
                    } else if state.omit_validity {
                        String::new()
                    } else {
                        let code = if state.lowercase {
                            "uidvalidity"
                        } else {
                            "UIDVALIDITY"
                        };
                        format!("* OK [{code} {}] UIDs valid\r\n", state.validity)
                    };
                    format!(
                        "* {exists} EXISTS\r\n* FLAGS (\\Seen \\Flagged)\r\n\
                         {validity}{tag} OK [READ-WRITE] selected\r\n"
                    )
                }
                ["UID", "SEARCH", "ALL"] if self.selected => {
                    let noise = self.lock().search_noise.take();
                    if let Some(noise) = noise {
                        self.send(&noise)?;
                    }
                    let uids: Vec<String> = self
                        .lock()
                        .inbox()
                        .iter()
                        .map(|m| m.uid.to_string())
                        .collect();
                    let search = if self.lock().lowercase {
                        "search"
                    } else {
                        "SEARCH"
                    };
                    format!("* {search} {}\r\n{tag} OK done\r\n", uids.join(" "))
                }
                ["UID", "FETCH", "1:*", "(UID", "RFC822.SIZE)"] if self.selected => {
                    let mut reply = String::new();
                    let mut state = self.lock();
                    if let Some(lines) = state.size_listing_reply {
                        reply.push_str(lines);
                    } else {
                        for (i, m) in state.inbox().iter().enumerate() {
                            reply.push_str(&format!(
                                "* {} FETCH (UID {} RFC822.SIZE {} FLAGS ({}))\r\n",
                                i + 1,
                                m.uid,
                                if state.underreport == Some(m.uid) {
                                    1
                                } else {
                                    m.raw.len()
                                },
                                m.flags.join(" ")
                            ));
                        }
                    }
                    if state.lowercase {
                        reply.make_ascii_lowercase();
                    }
                    reply.push_str(&format!("{tag} OK done\r\n"));
                    if let Some((replacement, notice)) = state.recreate_after_sizes.take() {
                        state.validity = RECREATED_VALIDITY;
                        *state.folders.get_mut("INBOX").unwrap() = vec![replacement];
                        if let Some(code) = notice.strip_prefix("TAGGED ") {
                            let from = format!("{tag} OK done\r\n");
                            assert!(reply.ends_with(&from));
                            reply.truncate(reply.len() - from.len());
                            reply.push_str(&format!("{tag} {code}\r\n"));
                        } else {
                            reply.push_str(&notice);
                        }
                    }
                    reply
                }
                ["UID", "FETCH", uid, "(UID", "BODY.PEEK[])"] if self.selected => {
                    let uid: u32 = uid.parse().unwrap();
                    if self.lock().stall_fetch == Some(uid) {
                        self.changed(|state| state.commands.push(format!("stalled {uid}")));
                        return Err(self.hold());
                    }
                    let prelude = self.lock().fetch_prelude.clone();
                    if let Some(prelude) = prelude {
                        self.send(&prelude)?;
                        return Err(self.hold());
                    }
                    let found = {
                        let mut state = self.lock();
                        if state.vanish_on_fetch == Some(uid) {
                            state
                                .folders
                                .get_mut("INBOX")
                                .unwrap()
                                .retain(|m| m.uid != uid);
                        }
                        state
                            .inbox()
                            .iter()
                            .enumerate()
                            .find(|(_, m)| m.uid == uid)
                            .map(|(i, m)| {
                                let raw = state.bodies.get(&uid).unwrap_or(&m.raw);
                                (i + 1, raw.clone())
                            })
                    };
                    let Some((seq, raw)) = found else {
                        self.send(format!("{tag} OK nothing\r\n").as_bytes())?;
                        continue;
                    };
                    let noise = self.lock().fetch_noise.take();
                    if let Some(noise) = noise {
                        self.send(&noise)?;
                    }
                    if self.lock().trickle_record == Some(uid) {
                        let mut reply =
                            format!("* {seq} FETCH (UID {uid} BODY[] {{{}}}\r\n", raw.len())
                                .into_bytes();
                        reply.extend_from_slice(&raw);
                        reply.extend_from_slice(format!(")\r\n{tag} OK done\r\n").as_bytes());
                        self.trickle(&reply)?;
                        continue;
                    }
                    let fetch = format!("* {seq} FETCH (UID {uid} BODY[] {{{}}}\r\n", raw.len());
                    let fetch = if self.lock().lowercase {
                        fetch.to_ascii_lowercase()
                    } else {
                        fetch
                    };
                    self.send(fetch.as_bytes())?;
                    if self.lock().cut_fetch == Some(uid) {
                        self.send(&raw[..raw.len() / 2])?;
                        return Err(End::Closed);
                    }
                    if self.lock().slow_fetch == Some(uid) {
                        for chunk in raw.chunks(raw.len().div_ceil(10)) {
                            sleep(Duration::from_millis(250));
                            self.send(chunk)?;
                        }
                    } else {
                        self.send(&raw)?;
                    }
                    let revalidated = self.lock().revalidate_on_fetch.take();
                    match revalidated {
                        Some((validity, reply)) => {
                            self.changed(|state| state.validity = validity);
                            format!(")\r\n{reply}{tag} OK done\r\n")
                        }
                        None => format!(")\r\n{tag} OK done\r\n"),
                    }
                }
                ["UID", "MOVE", uid, folder] if self.selected => {
                    let uid: u32 = uid.parse().unwrap();
                    let folder = folder.trim_matches('"').to_ascii_lowercase();
                    if self.lock().hold_moves {
                        self.changed(|state| state.held_moves.push(uid));
                        return Err(self.hold());
                    }
                    let mut state = self.lock();
                    let disconnect = state.drop_move.take();
                    if disconnect == Some(DropMove::Before) {
                        return Err(End::Closed);
                    }
                    if state.refuse_moves > 0 {
                        state.refuse_moves -= 1;
                        drop(state);
                        self.shared.1.notify_all();
                        format!("{tag} NO [TRYCREATE] {SECRET} has no such folder\r\n")
                    } else if let Some(i) = state.inbox().iter().position(|m| m.uid == uid) {
                        let mut message = state.folders.get_mut("INBOX").unwrap().remove(i);
                        message.uid = state.next_uid;
                        state.next_uid += 1;
                        state
                            .folders
                            .get_mut(&folder)
                            .expect("known folder")
                            .push(message);
                        let announced = state.deliver_on_move.take().map(|raw| {
                            state.deliver(raw, vec![]);
                            format!("* {} EXISTS\r\n", state.inbox().len())
                        });
                        drop(state);
                        self.shared.1.notify_all();
                        if disconnect == Some(DropMove::After) {
                            return Err(End::Closed);
                        }
                        format!(
                            "* {} EXPUNGE\r\n{}{tag} OK moved\r\n",
                            i + 1,
                            announced.unwrap_or_default()
                        )
                    } else {
                        format!("{tag} OK nothing to move\r\n")
                    }
                }
                ["IDLE"] if self.selected => {
                    let mut state = self.lock();
                    if state.drop_idles > 0 {
                        state.drop_idles -= 1;
                        return Err(End::Closed);
                    }
                    if state.refuse_idle {
                        drop(state);
                        format!("{tag} NO {SECRET} too many IDLE sessions\r\n")
                    } else {
                        drop(state);
                        self.idle(&tag)?;
                        continue;
                    }
                }
                ["NOOP"] => format!("{tag} OK done\r\n"),
                ["LOGOUT"] => {
                    self.send(format!("* BYE bye\r\n{tag} OK done\r\n").as_bytes())?;
                    return Ok(());
                }
                _ => {
                    self.changed(|state| state.violations.push(command.to_owned()));
                    format!("{tag} BAD not allowed here\r\n")
                }
            };
            self.send(reply.as_bytes())?;
        }
    }

    /// Sends `plaintext` as one TLS record, its encrypted bytes 40 pieces 250 ms apart: each
    /// gap well within a 1 s timeout, the whole far beyond it.
    fn trickle(&mut self, plaintext: &[u8]) -> Result<(), End> {
        let conn = &mut self.stream.conn;
        conn.writer().write_all(plaintext).unwrap();
        let mut record = Vec::new();
        while conn.wants_write() {
            conn.write_tls(&mut record).unwrap();
        }
        // One record: a 5-byte header whose length covers everything after it.
        assert_eq!(
            usize::from(u16::from_be_bytes([record[3], record[4]])) + 5,
            record.len()
        );
        for piece in record.chunks(record.len().div_ceil(40)) {
            sleep(Duration::from_millis(250));
            self.stream.sock.write_all(piece).map_err(|_| End::Closed)?;
        }
        self.changed(|state| state.trickled = true);
        Ok(())
    }

    /// Announces new INBOX mail with EXISTS until the client sends DONE.
    fn idle(&mut self, tag: &str) -> Result<(), End> {
        let early = {
            let mut state = self.lock();
            state.deliver_before_idle.take().map(|raw| {
                state.deliver(raw, vec![]);
                state.inbox().len()
            })
        };
        if let Some(now) = early {
            self.send(format!("* {now} EXISTS\r\n").as_bytes())?;
        }
        let mut known = self.lock().inbox().len();
        self.send(b"+ idling\r\n")?;
        let noise = self.lock().idle_noise.take();
        if let Some(noise) = noise {
            self.send(noise.as_bytes())?;
        }
        self.changed(|state| state.idling += 1);
        let ended = loop {
            match self.line(Duration::from_millis(20)) {
                Ok(Some(line)) if line == "DONE" => {
                    self.changed(|state| state.commands.push(line));
                    break Ok(());
                }
                Ok(Some(line)) => {
                    self.changed(|state| state.violations.push(format!("in IDLE: {line}")));
                }
                Ok(None) => {}
                Err(end) => break Err(end),
            }
            let now = self.lock().inbox().len();
            if now > known {
                known = now;
                if let Err(end) = self.send(format!("* {now} EXISTS\r\n").as_bytes()) {
                    break Err(end);
                }
            }
        };
        self.changed(|state| state.idling -= 1);
        ended?;
        self.send(format!("{tag} OK idle done\r\n").as_bytes())
    }
}

/// An isolated service home: private socket and state directories, a private password file
/// and a settings file pointing at the peer.
struct Home {
    dir: TempDir,
}

impl Home {
    fn new(peer: &Peer, extra: &str) -> Self {
        let home = Self::isolated();
        home.configure(
            peer,
            &format!("ca_file = \"{}\"\n{extra}", fixture("ca.pem").display()),
        );
        home
    }

    fn isolated() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("hex-mail")
            .tempdir_in("/tmp")
            .unwrap();
        for private in ["run", "state"] {
            fs::create_dir(dir.path().join(private)).unwrap();
            fs::set_permissions(dir.path().join(private), fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        let home = Self { dir };
        fs::write(home.path("password"), format!("{PASSWORD}\n")).unwrap();
        fs::set_permissions(home.path("password"), fs::Permissions::from_mode(0o600)).unwrap();
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn configure(&self, peer: &Peer, mailbox: &str) {
        fs::write(
            self.path("hex.toml"),
            format!(
                "socket = \"{}\"\nstate = \"{}\"\n[mailbox]\nhost = \"127.0.0.1\"\nport = {}\n\
                 user = \"{USER}\"\npassword_file = \"{}\"\ncategory = \"ER\"\n{mailbox}",
                self.path("run/hex.sock").display(),
                self.path("state").display(),
                peer.port,
                self.path("password").display(),
            ),
        )
        .unwrap();
    }

    fn spawn(&self) -> Running {
        Running(Some(self.command().spawn().unwrap()))
    }

    fn spawn_logged(&self, path: &Path) -> Running {
        Running(Some(
            self.command()
                .stderr(fs::File::create(path).unwrap())
                .spawn()
                .unwrap(),
        ))
    }

    fn assert_private_log(&self, log: &str, extra: &[&str]) {
        let state = self.path("state");
        let canonical = fs::canonicalize(&state).unwrap();
        for private in [
            PASSWORD,
            SECRET,
            documents::FILE,
            state.to_str().unwrap(),
            canonical.to_str().unwrap(),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        {
            assert!(
                !log.contains(private),
                "leaked private value {private}: {log}"
            );
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(SERVER);
        command
            .arg("--config")
            .arg(self.path("hex.toml"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        command
    }

    /// Spawns the service unable to grow any file beyond `bytes`: a write past it fails with
    /// `EFBIG`, as on a full disk.
    fn spawn_with_file_limit(&self, bytes: u64) -> Running {
        let mut command = self.command();
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                let limit = libc::rlimit {
                    rlim_cur: bytes as libc::rlim_t,
                    rlim_max: bytes as libc::rlim_t,
                };
                // Ignored, SIGXFSZ would kill the service instead of failing the write.
                if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
                    || libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Running(Some(command.spawn().unwrap()))
    }

    /// Answers a status query over the control socket.
    fn status(&self) -> String {
        let deadline = Instant::now() + BOUND;
        loop {
            if let Ok(mut stream) =
                std::os::unix::net::UnixStream::connect(self.path("run/hex.sock"))
            {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream.write_all(b"status\n").unwrap();
                let mut reply = String::new();
                let _ = stream.read_to_string(&mut reply);
                return reply;
            }
            assert!(Instant::now() < deadline, "service did not come up");
            sleep(Duration::from_millis(20));
        }
    }

    /// The service's durable state; only while no service holds it.
    fn store(&self, peer: &Peer) -> (SqliteIntakeStore, MailSource) {
        let store = SqliteIntakeStore::open(&self.path("state")).unwrap();
        (store, MailSource::new(USER, "127.0.0.1", peer.port))
    }
}

fn seed_intake(
    store: &SqliteIntakeStore,
    source: &MailSource,
    uid: u32,
    at: OccurredAt,
    raw: &[u8],
) -> (IntakeId, RunId) {
    let intake = IntakeId::derive(raw);
    let run = RunId::generate();
    let accepted = IntakeAccepted {
        id: EventId::generate(),
        intake,
        run,
        delivery: MailDelivery {
            validity: UidValidity::new(VALIDITY).unwrap(),
            uid: Uid::new(uid).unwrap(),
        },
        category: Category::Er,
        at,
    };
    store.accept(source, &accepted, raw).unwrap();
    (intake, run)
}

struct Running(Option<Child>);

impl Running {
    fn signal(&self, signal: libc::c_int) {
        let pid = self.0.as_ref().unwrap().id() as libc::pid_t;
        // SAFETY: plain kill(2) on our own child's pid.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    /// SIGTERM, then the exit within 5 s; returns stderr.
    fn stop(mut self) -> String {
        self.signal(libc::SIGTERM);
        let started = Instant::now();
        let out = wait(self.0.take().unwrap());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(out.status.success(), "{out:?}");
        let log = String::from_utf8(out.stderr).unwrap();
        assert!(
            !log.contains(SECRET) && !log.contains(PASSWORD),
            "leaked: {log}"
        );
        log
    }

    fn kill(mut self) -> String {
        self.signal(libc::SIGKILL);
        String::from_utf8(wait(self.0.take().unwrap()).stderr).unwrap()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait(mut child: Child) -> Output {
    let deadline = Instant::now() + BOUND;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("process did not exit in time");
        }
        sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn message(uid: u32, flags: Vec<&'static str>, raw: Vec<u8>) -> Message {
    Message { uid, flags, raw }
}

fn wait_for_log(path: &Path, done: impl Fn(&str) -> bool) {
    let deadline = Instant::now() + BOUND;
    loop {
        let log = fs::read_to_string(path).unwrap();
        if done(&log) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for log: {log}"
        );
        sleep(Duration::from_millis(10));
    }
}

fn combined_service(fd_limit: Option<libc::rlim_t>) -> (Home, Running) {
    // Drop the first Slack connection, then refuse all retries.
    let slack = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = slack.local_addr().unwrap().port();
    thread::spawn(move || drop(slack.accept().unwrap()));
    let raw = b"Content-Type: application/pdf\r\n\r\n%PDF-combined";
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], raw.to_vec())],
    );
    let home = Home::new(
        &peer,
        &format!("poll_secs = 3600\n{}", slack::settings(port)),
    );
    let log_path = home.path("combined.log");
    let mut command = home.command();
    command
        .envs(slack::TOKENS)
        .stderr(fs::File::create(&log_path).unwrap());
    if let Some(limit) = fd_limit {
        // SAFETY: setrlimit is async-signal-safe between fork and exec.
        unsafe {
            command.pre_exec(move || {
                let limit = libc::rlimit {
                    rlim_cur: limit,
                    rlim_max: limit,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let server = Running(Some(command.spawn().unwrap()));
    peer.wait_for("mail accepted and watcher idling", |state| {
        state.folder(ACCEPTED).len() == 1 && state.idling == 1
    });
    wait_for_log(&log_path, |log| {
        log.contains("connection failed:") && log.contains("extracted 1 Document(s)")
    });
    (home, server)
}

#[test]
fn a_flag_containing_uidvalidity_does_not_block_intake() {
    let flagged = email("flagged", 5);
    let unflagged = email("unflagged", 5);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec!["OldUidValidityBackup"], flagged.clone()),
            message(2, vec![], unflagged.clone()),
        ],
    );
    let home = Home::new(&peer, "");
    let server = home.spawn();
    // The peer includes each message's FLAGS in its default size listing.
    peer.wait_for("both moves or a reconnect", |s| {
        s.folder(ACCEPTED).len() == 2 || s.greeted >= 2
    });
    let log = server.stop();

    let (store, source) = home.store(&peer);
    let intakes = store.intakes(&source).unwrap();
    let raws: Vec<_> = intakes.iter().map(|i| i.raw.as_deref()).collect();
    assert_eq!(
        raws,
        [Some(flagged.as_slice()), Some(unflagged.as_slice())],
        "{log}"
    );
    let state = peer.state();
    assert!(state.inbox().is_empty());
    let accepted: Vec<_> = state
        .folder(ACCEPTED)
        .iter()
        .map(|m| (m.flags.clone(), m.raw.as_slice()))
        .collect();
    assert_eq!(
        accepted,
        [
            (vec!["OldUidValidityBackup"], flagged.as_slice()),
            (vec![], unflagged.as_slice()),
        ]
    );
}

#[test]
fn combined_service_stops_on_sigterm() {
    let (home, server) = combined_service(None);
    assert!(home.status().starts_with("status running"));
    server.stop();
    assert!(!home.path("run/hex.sock").exists());
    assert!(!home.path("run/hex.sock.bound").exists());
}

#[test]
fn combined_service_stops_on_control_accept_failure() {
    // Hold requests open until the service runs out of descriptors in accept().
    let (home, mut server) = combined_service(Some(18));
    assert!(home.status().starts_with("status running"));
    let socket = home.path("run/hex.sock");
    let mut clients = Vec::new();
    for _ in 0..=hex_adapters::control::MAX_CONNECTIONS {
        match std::os::unix::net::UnixStream::connect(&socket) {
            Ok(client) => clients.push(client),
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => break,
            Err(error) => panic!("cannot open control connection: {error}"),
        }
    }
    let out = wait(server.0.take().unwrap());
    let log = fs::read_to_string(home.path("combined.log")).unwrap();
    assert_eq!(out.status.code(), Some(1), "{log}");
    let expected = io::Error::from_raw_os_error(libc::EMFILE);
    assert!(log.contains(&format!("failed: {expected}")), "{log}");
    assert!(!socket.exists());
    assert!(!home.path("run/hex.sock.bound").exists());
}

#[test]
fn read_and_unread_mail_is_accepted_moved_with_its_flags_and_new_mail_arrives_by_idle() {
    let unread = email("unread", 10);
    let read = email("read", 20);
    let oversized = email("oversized", 3000);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(11, vec![], unread.clone()),
            message(12, vec!["\\Seen", "\\Flagged"], read.clone()),
            message(13, vec!["\\Seen"], oversized.clone()),
        ],
    );
    // Polling is far off: only IDLE can notice the later delivery in time.
    let home = Home::new(&peer, "max_message_bytes = 2048\npoll_secs = 3600\n");
    let server = home.spawn();
    assert!(home.status().starts_with("status running"));

    peer.wait_for("the initial scan", |s| {
        s.inbox().is_empty() && s.folder(ACCEPTED).len() == 2 && s.idling == 1
    });
    {
        let state = peer.state();
        let accepted: Vec<_> = state
            .folder(ACCEPTED)
            .iter()
            .map(|m| (m.flags.clone(), m.raw.clone()))
            .collect();
        assert_eq!(
            accepted,
            [
                (vec![], unread.clone()),
                (vec!["\\Seen", "\\Flagged"], read.clone())
            ]
        );
        assert_eq!(state.folder(FAILED).len(), 1);
        assert_eq!(state.folder(FAILED)[0].flags, ["\\Seen"]);
        assert_eq!(state.folder(FAILED)[0].raw, oversized);
        // The oversized email was refused by its size, never downloaded.
        assert!(
            !state
                .commands
                .iter()
                .any(|c| c == "UID FETCH 13 (UID BODY.PEEK[])")
        );
    }

    let later = email("later", 5);
    peer.deliver(later.clone(), vec![]);
    peer.wait_for("the IDLE delivery", |s| s.folder(ACCEPTED).len() == 3);

    assert!(home.status().starts_with("status running"));
    let log = server.stop();
    assert!(
        log.contains("hex-server: accepting mail from INBOX"),
        "{log}"
    );
    assert!(log.contains("refused, failed run run_"), "{log}");
    assert!(log.contains("larger than the 2048-byte limit"), "{log}");

    let state = peer.state();
    assert!(state.violations.is_empty(), "{:?}", state.violations);
    assert!(
        state
            .commands
            .iter()
            .all(|c| !c.contains("FETCH") || c.contains("PEEK") || c.contains("RFC822.SIZE"))
    );
    drop(state);

    let (store, source) = home.store(&peer);
    let intakes = store.intakes(&source).unwrap();
    let raws: Vec<_> = intakes.iter().map(|i| i.raw.clone()).collect();
    assert_eq!(raws, [Some(unread), Some(read), Some(later)]);
    assert!(intakes.iter().all(|i| i.category == Category::Er));
    let failures = store.failures(&source).unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].delivery.uid.get(), 13);
    assert_eq!(
        failures[0].refusal,
        Refusal::TooLarge {
            size: oversized.len() as u64,
            limit: 2048
        }
    );
    assert!(
        log.contains(&format!("refused, failed run {}", failures[0].run)),
        "{log}"
    );
}

#[test]
fn obsolete_intake_schema_stops_startup_before_opening_other_state() {
    let peer = Peer::start("IMAP4rev1 MOVE", vec![]);
    let home = Home::new(&peer, "");
    let path = home.path("state/intake.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE preserved (value TEXT); INSERT INTO preserved VALUES ('kept'); PRAGMA user_version = 3")
        .unwrap();
    let before = fs::read(&path).unwrap();

    let output = wait(home.command().spawn().unwrap());
    assert_eq!(output.status.code(), Some(1));
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(log.contains("hex-server: cannot open Intake store: stored schema version 3 is not supported (this build reads 5); stop hex and remove intake.sqlite and documents.sqlite together"), "{log}");
    assert!(fs::read(path).unwrap() == before);
    assert_eq!(fs::read_dir(home.path("state")).unwrap().count(), 1);
    assert!(peer.state().commands.is_empty());
}

#[test]
fn extraction_survives_restart_without_blocking_mail_and_wakes_on_new_acceptance() {
    const NAME: &str = "SENTINEL-filename-6342.pdf";
    const PDF: &[u8] = b"%PDF-1.7\0SENTINEL-document-6342";
    let mut good =
        b"From: supplier@example.test\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
         --b\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo@x\">\r\n\
         --b\r\nContent-Type: image/png\r\nContent-ID: <logo@x>\r\n\
         Content-Disposition: attachment\r\n\r\n"
            .to_vec();
    good.extend([b'x'; 10 * 1024]);
    good.extend(format!(
        "\r\n--b\r\nContent-Type: application/pdf\r\nContent-Disposition: inline; filename={NAME}\r\n\r\n"
    ).bytes());
    good.extend(PDF);
    good.extend(b"\r\n--b--\r\n");
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], email("no-documents", 5)),
            message(2, vec![], b"not an email header".to_vec()),
            message(3, vec!["\\Seen"], good.clone()),
        ],
    );
    let home = Home::new(&peer, "poll_secs = 3600\n");
    let state_dir = home.path("state");
    let document_file = state_dir.join(documents::FILE);
    fs::create_dir(&document_file).unwrap();
    let first_log_path = home.path("extraction-first.log");
    let log_path = home.path("extraction-restarted.log");
    let first = home.spawn_logged(&first_log_path);
    assert!(home.status().starts_with("status running"));
    peer.wait_for("all mail moved despite unavailable Document storage", |s| {
        s.folder(ACCEPTED).len() == 3 && s.idling == 1
    });
    wait_for_log(&first_log_path, |log| {
        log.contains("cannot open Document store")
    });
    first.kill();
    let (intake, source) = home.store(&peer);
    let before = intake.intakes(&source).unwrap();
    let mut after = 0;
    for mail in &before {
        let (position, row) = intake.next_pending(after).unwrap().unwrap();
        assert_eq!(row.unwrap(), mail.id);
        after = position;
    }
    assert!(intake.next_pending(after).unwrap().is_none());
    assert!(before.iter().all(|mail| mail.state == IntakeState::Pending));
    drop(intake);
    fs::remove_dir(&document_file).unwrap();

    // Reproduce a crash after a Document was written but before the Intake was recorded.
    let id = DocumentId::derive(before[2].id, PartPosition::new(3));
    let first_storage = SystemClock.now();
    let store = SqliteDocumentStore::open(&state_dir).unwrap();
    store
        .put(
            id,
            &Document {
                kind: DocumentType::Pdf,
                name: Some(NAME.into()),
                bytes: PDF.into(),
            },
            first_storage,
        )
        .unwrap();
    drop(store);

    let restarted = home.spawn_logged(&log_path);
    assert!(home.status().starts_with("status running"));
    let recovered = format!("Intake {} extracted 1 Document(s): {id}", before[2].id);
    wait_for_log(&log_path, |log| log.contains(&recovered));
    peer.wait_for("IDLE after restart", |s| s.idling == 1);
    peer.state().hold_moves = true;
    let fresh_raw = [&b"Message-ID: <fresh@example.test>\r\n"[..], &good].concat();
    let fresh = peer.deliver(fresh_raw.clone(), vec![]);
    peer.wait_for("the new delivery's held MOVE", |s| s.held_moves == [fresh]);
    // The acceptance wake must reach extraction without waiting for MOVE.
    wait_for_log(&log_path, |log| {
        log.matches("extracted 1 Document(s):").count() == 2
    });
    assert_eq!(
        peer.state().inbox(),
        [message(fresh, vec![], fresh_raw.clone())]
    );
    restarted.stop();

    let first_log = fs::read_to_string(&first_log_path).unwrap();
    let log = fs::read_to_string(&log_path).unwrap();
    eprint!("{first_log}{log}");
    assert!(!log.contains("expired 0 Document(s)"), "{log}");
    for log in [&first_log, &log] {
        home.assert_private_log(
            log,
            &[NAME, "SENTINEL-document-6342", "supplier@example.test"],
        );
    }
    let (intake, source) = home.store(&peer);
    let after = intake.intakes(&source).unwrap();
    assert_eq!(after.len(), 4);
    assert_eq!(after[3].delivery.uid.get(), fresh);
    for (mail, cause) in [
        (&after[0], IntakeFailure::NoDocuments),
        (&after[1], IntakeFailure::UnreadableEmail),
    ] {
        assert_eq!(mail.state, IntakeState::Failed(cause));
        let failure = format!("Intake {} failed (run {}): {cause}", mail.id, mail.run);
        assert_eq!(log.matches(&failure).count(), 1, "{log}");
    }
    let store = SqliteDocumentStore::open(&state_dir).unwrap();
    for mail in &after[2..] {
        assert_eq!(mail.state, IntakeState::Extracted);
        assert_eq!(mail.raw, None);
        let document_id = DocumentId::derive(mail.id, PartPosition::new(3));
        let stored = store.get(document_id).unwrap().unwrap();
        assert_eq!(stored.document.kind, DocumentType::Pdf);
        assert_eq!(stored.document.name.as_deref(), Some(NAME));
        assert_eq!(stored.document.bytes.as_ref(), PDF);
        if document_id == id {
            assert_eq!(stored.stored_at, first_storage);
        }
        assert!(
            store
                .get(DocumentId::derive(mail.id, PartPosition::new(2)))
                .unwrap()
                .is_none()
        );
    }
    assert!(intake.next_pending(0).unwrap().is_none());
    let state = peer.state();
    assert_eq!(state.folder(ACCEPTED)[2].flags, ["\\Seen"]);
    assert!(state.folder(FAILED).is_empty());
    assert!(state.violations.is_empty(), "{:?}", state.violations);
}

/// Park only after a real store call has returned and released its transaction.
struct InterruptedExtraction<'a> {
    intakes: SqliteIntakeStore,
    documents: SqliteDocumentStore,
    marker: &'a Path,
    stop_after: (usize, usize),
    stored: Cell<usize>,
    handed_off: Cell<usize>,
}

impl InterruptedExtraction<'_> {
    fn park_at_boundary(&self) {
        if (self.stored.get(), self.handed_off.get()) == self.stop_after {
            fs::write(self.marker, "committed").unwrap();
            loop {
                thread::park();
            }
        }
    }
}

impl IntakeWork for InterruptedExtraction<'_> {
    fn last_pending(&self) -> Result<i64, LedgerError> {
        self.intakes.last_pending()
    }

    fn next_pending(&self, after: i64) -> Result<Option<PendingIntakeRow>, LedgerError> {
        self.intakes.next_pending(after)
    }

    fn load_pending(&self, id: IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError> {
        self.intakes.load_pending(id)
    }

    fn hand_off(&self, received: &DocumentReceived) -> Result<(), LedgerError> {
        self.intakes.hand_off(received)?;
        self.handed_off.set(self.handed_off.get() + 1);
        self.park_at_boundary();
        Ok(())
    }

    fn record_extracted(&self, id: IntakeId, run: RunId) -> Result<(), LedgerError> {
        self.intakes.record_extracted(id, run)
    }

    fn record_failed(
        &self,
        id: IntakeId,
        run: RunId,
        cause: IntakeFailure,
    ) -> Result<(), LedgerError> {
        self.intakes.record_failed(id, run, cause)
    }
}

impl DocumentStore for InterruptedExtraction<'_> {
    fn put(
        &self,
        id: DocumentId,
        document: &Document<'_>,
        at: OccurredAt,
    ) -> Result<(), DocumentStoreError> {
        self.documents.put(id, document, at)?;
        self.stored.set(self.stored.get() + 1);
        self.park_at_boundary();
        Ok(())
    }

    fn get(&self, id: DocumentId) -> Result<Option<StoredDocument>, DocumentReadError> {
        self.documents.get(id)
    }

    fn purge_through(&self, cutoff: OccurredAt) -> Result<usize, LedgerError> {
        self.documents.purge_through(cutoff)
    }
}

#[test]
fn extraction_child() {
    let Some(state) = std::env::var_os("HEX_TEST_HANDOFF_STATE").map(PathBuf::from) else {
        return;
    };
    let stop_after = (
        std::env::var("HEX_TEST_HANDOFF_STORED")
            .unwrap()
            .parse()
            .unwrap(),
        std::env::var("HEX_TEST_HANDOFF_REGISTERED")
            .unwrap()
            .parse()
            .unwrap(),
    );
    let store = InterruptedExtraction {
        intakes: SqliteIntakeStore::open(&state).unwrap(),
        documents: SqliteDocumentStore::open(&state).unwrap(),
        marker: &state.join("parked"),
        stop_after,
        stored: Cell::new(0),
        handed_off: Cell::new(0),
    };
    let (_, intake) = store.next_pending(0).unwrap().unwrap();
    let result = ExtractDocuments::new(&store, &MimeEmail::default(), &store, &SystemClock)
        .extract(intake.unwrap());
    panic!("extraction did not park at {stop_after:?}: {result:?}");
}

#[test]
fn killed_during_handoffs_resumes_all_documents_without_replacing_work() {
    let mut raw = b"Message-ID: <five-pdfs@example.test>\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n".to_vec();
    let payloads = (1..=5)
        .map(|part| format!("%PDF-1.7 {SECRET}-{part}"))
        .collect::<Vec<_>>();
    for pdf in &payloads {
        raw.extend_from_slice(
            format!("--b\r\nContent-Type: application/pdf\r\n\r\n{pdf}\r\n").as_bytes(),
        );
    }
    raw.extend_from_slice(b"--b--\r\n");

    // Third handoff, fourth stored Document before its event, last event before completion.
    for (stored, registered) in [(3, 3), (4, 3), (5, 5)] {
        let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
        let home = Home::new(&peer, "");
        let state = home.path("state");
        let (intakes, source) = home.store(&peer);
        let (intake, run) = seed_intake(&intakes, &source, 1, SystemClock.now(), &raw);
        drop(intakes);
        let marker = state.join("parked");
        fs::write(&marker, "").unwrap();
        let child = Running(Some(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "extraction_child", "--nocapture"])
                .env("HEX_TEST_HANDOFF_STATE", &state)
                .env("HEX_TEST_HANDOFF_STORED", stored.to_string())
                .env("HEX_TEST_HANDOFF_REGISTERED", registered.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ));
        wait_for_log(&marker, |text| text == "committed");
        child.kill();

        let ids = (1..=5)
            .map(|part| DocumentId::derive(intake, PartPosition::new(part)))
            .collect::<Vec<_>>();
        let inspect = |stored, registered, pending| {
            let (intakes, source) = home.store(&peer);
            let rows = intakes.intakes(&source).unwrap();
            let [row] = rows.as_slice() else {
                panic!("expected exactly one Intake");
            };
            assert_eq!((row.id, row.run), (intake, run));
            assert_eq!(
                (row.state, row.raw.as_deref()),
                if pending {
                    (IntakeState::Pending, Some(raw.as_slice()))
                } else {
                    (IntakeState::Extracted, None)
                }
            );
            let events = intakes.document_handoffs().unwrap();
            assert_eq!(events.len(), registered);
            let documents = SqliteDocumentStore::open(&state).unwrap();
            for (index, (&id, pdf)) in ids.iter().zip(&payloads).enumerate() {
                let found = documents.get(id).unwrap();
                if index >= stored {
                    assert!(found.is_none(), "unexpected bytes for {id}");
                    continue;
                }
                let document = found.unwrap();
                assert_eq!(document.document.bytes.as_ref(), pdf.as_bytes());
                assert_eq!(document.document.kind, DocumentType::Pdf);
                if let Some((event, consumers)) = events.get(index) {
                    assert_eq!((event.document, event.intake), (id, intake));
                    assert_eq!(
                        consumers,
                        &[DocumentConsumer::Filing, DocumentConsumer::Forwarding]
                    );
                    if pending {
                        assert_eq!(event.at, document.stored_at);
                    }
                }
            }
            events
        };
        let before = inspect(stored, registered, true);

        let log_path = home.path("handoff.log");
        let server = home.spawn_logged(&log_path);
        let extracted = format!("Intake {intake} extracted 5 Document(s):");
        wait_for_log(&log_path, |log| log.contains(&extracted));
        peer.wait_for("recorded delivery moved", |s| {
            s.folder(ACCEPTED).len() == 1 && s.idling == 1
        });
        server.stop();
        let log = fs::read_to_string(&log_path).unwrap();
        eprint!("{log}");
        home.assert_private_log(&log, &["five-pdfs@example.test"]);
        assert_eq!(log.matches(&extracted).count(), 1);
        assert!(
            peer.state()
                .commands
                .iter()
                .all(|c| !c.contains("BODY.PEEK"))
        );
        let complete = inspect(5, 5, false);
        assert_eq!(&complete[..registered], before);

        let server = home.spawn();
        peer.wait_for("second restart reached IDLE", |s| s.idling == 1);
        let repeat = peer.deliver(email("five-pdfs", 0), vec![]);
        peer.wait_for("repeat moved", |s| {
            s.folder(ACCEPTED).len() == 2 && s.idling == 1
        });
        let log = server.stop();
        assert!(
            log.contains(&format!(
                "INBOX {VALIDITY}/{repeat} repeat delivery for Intake {intake}"
            )),
            "{log}"
        );
        assert!(!log.contains(&extracted), "{log}");
        assert_eq!(inspect(5, 5, false), complete);
    }
}

#[test]
fn startup_expires_queued_and_failed_documents_without_refetching_mail() {
    const NAME: &str = "private-retention-name.pdf";
    const PDF: &[u8] = b"%PDF-1.7 private-retention-content";
    let mail = |state| {
        format!(
            "Message-ID: <{state}@example.test>\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename={NAME}\r\n\r\n"
        )
        .bytes()
        .chain(PDF.iter().copied())
        .collect::<Vec<_>>()
    };
    let raw = mail("queued");
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    let home = Home::new(&peer, "");
    let config = home.path("hex.toml");
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("document_retention_days = 3\n{settings}")).unwrap();
    let (intakes, source) = home.store(&peer);
    let state_dir = home.path("state");
    let documents = SqliteDocumentStore::open(&state_dir).unwrap();
    let now = SystemClock.now();
    let old = OccurredAt::from_unix_millis(now.unix_millis() - 4 * 86_400_000);
    let young = OccurredAt::from_unix_millis(now.unix_millis() - 2 * 86_400_000);
    let document = Document {
        kind: DocumentType::Pdf,
        name: Some(NAME.into()),
        bytes: PDF.into(),
    };
    let [(queued, queued_doc), (failed, failed_doc), (_, young_doc)] = [
        (1, old, raw.as_slice()),
        (2, old, &mail("failed")),
        (3, young, &mail("young")),
    ]
    .map(|(uid, at, raw)| {
        let (intake, run) = seed_intake(&intakes, &source, uid, at, raw);
        match uid {
            2 => intakes
                .record_failed(intake, run, IntakeFailure::UnreadableEmail)
                .unwrap(),
            3 => intakes.record_extracted(intake, run).unwrap(),
            _ => {}
        }
        let id = DocumentId::derive(intake, PartPosition::new(0));
        documents.put(id, &document, at).unwrap();
        (intake, id)
    });
    drop(documents);
    drop(intakes);

    let log_path = home.path("expiry.log");
    let server = home.spawn_logged(&log_path);
    let extracted = format!("Intake {queued} extracted 1 Document(s): {queued_doc}");
    wait_for_log(&log_path, |log| log.contains(&extracted));
    peer.wait_for("queued Intake moved without refetch", |s| {
        s.folder(ACCEPTED).len() == 1
    });
    server.stop();
    let log = fs::read_to_string(log_path).unwrap();
    eprint!("{log}");
    assert_eq!(log.matches("expired 2 Document(s)").count(), 1, "{log}");
    home.assert_private_log(&log, &[NAME, "private-retention-content"]);
    let documents = SqliteDocumentStore::open(&state_dir).unwrap();
    for id in [queued_doc, failed_doc] {
        assert!(
            matches!(documents.get(id), Err(DocumentReadError::Expired(e)) if e.document == id && e.stored_at == old)
        );
    }
    let stored = documents.get(young_doc).unwrap().unwrap();
    assert!(stored.document == document);
    assert_eq!(stored.stored_at, young);
    let (intakes, source) = home.store(&peer);
    let rows = intakes.intakes(&source).unwrap();
    let events = intakes.document_handoffs().unwrap();
    let [(event, consumers)] = events.as_slice() else {
        panic!("expected exactly one handoff event, found {events:?}");
    };
    assert_eq!((event.intake, event.document), (queued, queued_doc));
    assert_eq!(
        consumers,
        &[DocumentConsumer::Filing, DocumentConsumer::Forwarding]
    );
    assert!(
        rows.iter().any(|row| row.id == queued
            && row.state == IntakeState::Extracted
            && row.raw.is_none())
    );
    assert!(
        rows.iter().any(|row| row.id == failed
            && row.state == IntakeState::Failed(IntakeFailure::UnreadableEmail))
    );
    let state = peer.state();
    assert!(
        state
            .commands
            .iter()
            .all(|command| !command.contains("BODY")),
        "{:?}",
        state.commands
    );
    assert!(state.violations.is_empty(), "{:?}", state.violations);
}

#[test]
fn a_failed_cleanup_is_logged_safely_and_does_not_stop_extraction() {
    const NAME: &str = "private-cleanup-name.pdf";
    const PDF: &[u8] = b"%PDF-1.7 private-cleanup-content";
    let raw = [b"Content-Type: application/pdf\r\n\r\n".as_slice(), PDF].concat();
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    let home = Home::new(&peer, "");
    let state_dir = home.path("state");
    let (intakes, source) = home.store(&peer);
    let (queued, _) = seed_intake(&intakes, &source, 1, SystemClock.now(), &raw);
    drop(intakes);
    let due = DocumentId::derive(IntakeId::derive(b"due document"), PartPosition::new(0));
    let document = Document {
        kind: DocumentType::Pdf,
        name: Some(NAME.into()),
        bytes: PDF.into(),
    };
    let documents = SqliteDocumentStore::open(&state_dir).unwrap();
    documents
        .put(due, &document, OccurredAt::from_unix_millis(1))
        .unwrap();
    drop(documents);
    rusqlite::Connection::open(state_dir.join(documents::FILE))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_cleanup BEFORE INSERT ON documents
             WHEN NEW.bytes IS NULL
             BEGIN SELECT RAISE(ABORT, 'private-trigger-text'); END;",
        )
        .unwrap();

    let log_path = home.path("cleanup.log");
    let server = home.spawn_logged(&log_path);
    let extracted = format!("Intake {queued} extracted 1 Document(s)");
    wait_for_log(&log_path, |log| log.contains(&extracted));
    server.stop();
    let log = fs::read_to_string(log_path).unwrap();
    eprint!("{log}");
    assert!(
        log.contains("cannot clean up expired Documents: cannot expire Document bytes"),
        "{log}"
    );
    home.assert_private_log(
        &log,
        &["private-trigger-text", NAME, "private-cleanup-content"],
    );
    let documents = SqliteDocumentStore::open(&state_dir).unwrap();
    assert!(documents.get(due).unwrap().unwrap().document == document);
    let (intakes, source) = home.store(&peer);
    assert!(
        intakes
            .intakes(&source)
            .unwrap()
            .iter()
            .any(|row| row.id == queued && row.state == IntakeState::Extracted)
    );
}

#[test]
fn without_idle_new_mail_is_found_by_polling() {
    let peer = Peer::start("IMAP4rev1 MOVE", vec![]);
    let home = Home::new(&peer, "poll_secs = 1\n");
    let server = home.spawn();
    peer.wait_for("the first scan", |s| {
        s.commands.iter().any(|c| c == "UID SEARCH ALL")
    });
    peer.deliver(email("polled", 5), vec!["\\Seen"]);
    peer.wait_for("the polled delivery", |s| s.folder(ACCEPTED).len() == 1);
    server.stop();
    let state = peer.state();
    assert_eq!(state.folder(ACCEPTED)[0].flags, ["\\Seen"]);
    assert!(!state.commands.iter().any(|c| c == "IDLE"));
    assert!(state.violations.is_empty(), "{:?}", state.violations);
}

#[test]
fn without_move_no_email_is_read_or_touched() {
    let raw = email("kept", 5);
    let peer = Peer::start("IMAP4rev1 IDLE", vec![message(1, vec![], raw.clone())]);
    let home = Home::new(&peer, "");
    let server = home.spawn();
    // A second login follows the first session's logged end.
    peer.wait_for("a second login", |s| s.logins >= 2);
    assert!(home.status().starts_with("status running"));
    let log = server.stop();
    assert!(
        log.contains("does not support MOVE; nothing is moved"),
        "{log}"
    );
    let state = peer.state();
    assert_eq!(state.inbox(), [message(1, vec![], raw)]);
    assert!(
        state
            .commands
            .iter()
            .all(|c| !c.contains("FETCH") && !c.contains("MOVE") && !c.contains("SELECT"))
    );
    assert!(state.violations.is_empty(), "{:?}", state.violations);
    drop(state);
    let (store, source) = home.store(&peer);
    assert!(store.intakes(&source).unwrap().is_empty());
}

#[test]
fn a_stalled_email_blocks_neither_other_mail_nor_status_nor_shutdown() {
    let stalled = email("stalled", 5);
    let other = email("other", 5);
    // Trickles out over 2.5 s, longer than the timeout, but never silent for as long.
    let slow = email("slow", 64 * 1024);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], stalled.clone()),
            message(2, vec!["\\Flagged"], other.clone()),
            message(3, vec![], slow.clone()),
        ],
    );
    peer.state().stall_fetch = Some(1);
    peer.state().slow_fetch = Some(3);
    let home = Home::new(&peer, "timeout_secs = 1\n");
    let server = home.spawn();
    peer.wait_for("the other emails", |s| s.folder(ACCEPTED).len() == 2);
    assert!(home.status().starts_with("status running"));
    {
        let state = peer.state();
        assert_eq!(state.folder(ACCEPTED)[0].raw, other);
        assert_eq!(state.folder(ACCEPTED)[1].raw, slow);
        assert_eq!(state.inbox(), [message(1, vec![], stalled)]);
        assert!(state.commands.iter().any(|c| c == "stalled 1"));
        let fetches = |uid| {
            let fetch = format!("UID FETCH {uid} (UID BODY.PEEK[])");
            state.commands.iter().filter(|c| **c == fetch).count()
        };
        assert_eq!(fetches(3), 1, "the slow email was fetched again");
    }
    // Shut down while the worker waits in IDLE, renewed only every few minutes.
    peer.wait_for("IDLE", |s| s.idling == 1);
    let log = server.stop();
    assert!(log.contains("INBOX 3857529045/1 stays in INBOX"), "{log}");
    assert!(log.contains("cannot fetch the email: timed out"), "{log}");
    let (store, source) = home.store(&peer);
    let raws: Vec<_> = store
        .intakes(&source)
        .unwrap()
        .into_iter()
        .map(|i| i.raw)
        .collect();
    assert_eq!(raws, [Some(other), Some(slow)]);
}

#[test]
fn an_email_trickled_within_one_tls_record_times_out_while_other_mail_passes() {
    let trickled = email("trickled", 5);
    let other = email("other", 5);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], trickled.clone()),
            message(2, vec![], other.clone()),
        ],
    );
    peer.state().trickle_record = Some(1);
    let home = Home::new(&peer, "timeout_secs = 1\n");
    let server = home.spawn();
    peer.wait_for("the other email", |s| s.folder(ACCEPTED).len() == 1);
    {
        let state = peer.state();
        // The record never finished, yet its fetch was given up and the next one served.
        assert!(!state.trickled, "the worker waited for the whole record");
        assert_eq!(state.folder(ACCEPTED)[0].raw, other);
        assert_eq!(state.inbox(), [message(1, vec![], trickled)]);
    }
    assert!(home.status().starts_with("status running"));
    let log = server.stop();
    assert!(log.contains("INBOX 3857529045/1 stays in INBOX"), "{log}");
    assert!(log.contains("cannot fetch the email: timed out"), "{log}");
}

#[test]
fn mail_announced_during_a_move_or_before_idle_starts_is_taken_at_once() {
    let first = email("first", 5);
    let during_move = email("during-move", 5);
    let before_idle = email("before-idle", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], first)]);
    peer.state().deliver_on_move = Some(during_move.clone());
    peer.state().deliver_before_idle = Some(before_idle.clone());
    // No polling and no IDLE renewal in time: only the announcements can be noticed.
    let home = Home::new(&peer, "poll_secs = 3600\n");
    let server = home.spawn();
    peer.wait_for("both announced emails", |s| {
        s.folder(ACCEPTED).len() == 3 && s.idling == 1
    });
    server.stop();
    let state = peer.state();
    assert_eq!(state.folder(ACCEPTED)[1].raw, during_move);
    assert_eq!(state.folder(ACCEPTED)[2].raw, before_idle);
    // One scan at start and one per announcement: neither SELECT's count, nor the
    // announcement already scanned, causes another.
    let scans = state
        .commands
        .iter()
        .filter(|c| *c == "UID SEARCH ALL")
        .count();
    assert_eq!(scans, 3, "{:?}", state.commands);
    assert!(state.violations.is_empty(), "{:?}", state.violations);
}

#[test]
fn an_email_larger_than_listed_is_refused_then_moved_to_failed_on_reconnecting() {
    let oversized = email("oversized", 3000);
    let small = email("small", 5);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec!["\\Seen"], oversized.clone()),
            message(2, vec![], small.clone()),
        ],
    );
    peer.state().underreport = Some(1);
    let home = Home::new(&peer, "max_message_bytes = 2048\n");
    let server = home.spawn();
    // Promptly: well before any deferral (a minute) would end.
    peer.wait_for("both placements", |s| {
        s.folder(FAILED).len() == 1 && s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    let log = server.stop();
    assert!(log.contains("is moved after reconnecting"), "{log}");
    {
        let state = peer.state();
        assert_eq!(state.folder(FAILED)[0].raw, oversized);
        assert_eq!(state.folder(FAILED)[0].flags, ["\\Seen"]);
        assert_eq!(state.folder(ACCEPTED)[0].raw, small);
        let fetches = state
            .commands
            .iter()
            .filter(|c| *c == "UID FETCH 1 (UID BODY.PEEK[])")
            .count();
        assert_eq!(fetches, 1, "{:?}", state.commands);
    }
    let (store, source) = home.store(&peer);
    let failures = store.failures(&source).unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].delivery.uid.get(), 1);
    assert_eq!(
        failures[0].refusal,
        Refusal::TooLarge {
            size: oversized.len() as u64,
            limit: 2048
        }
    );
    assert_eq!(store.intakes(&source).unwrap().len(), 1);
}

#[test]
fn a_lost_move_reply_still_names_the_failed_run() {
    let oversized = email("oversized-move", 3000);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], oversized.clone())],
    );
    peer.state().drop_move = Some(DropMove::After);
    let home = Home::new(&peer, "max_message_bytes = 2048\n");
    let server = home.spawn();
    peer.wait_for("the refused email moved and the service reconnected", |s| {
        s.folder(FAILED).len() == 1 && s.logins == 2 && s.idling == 1
    });
    let log = server.stop();
    {
        let state = peer.state();
        assert_eq!(state.folder(FAILED)[0].raw, oversized);
        let moves: Vec<_> = state
            .commands
            .iter()
            .filter(|c| c.starts_with("UID MOVE"))
            .collect();
        assert_eq!(moves, [&format!("UID MOVE 1 \"{FAILED}\"")]);
    }
    let (store, source) = home.store(&peer);
    assert!(store.intakes(&source).unwrap().is_empty());
    let failures = store.failures(&source).unwrap();
    assert_eq!(failures.len(), 1);
    assert!(
        log.contains(&format!(
            "INBOX {VALIDITY}/1: failed run {} is recorded, but MOVE outcome is uncertain:",
            failures[0].run
        )),
        "{log}"
    );
    assert!(!log.contains("stays in INBOX"), "{log}");
}

#[test]
fn an_email_of_exactly_the_limit_is_accepted_and_one_byte_more_refused() {
    let exact = email("exact", 100);
    let over = email("above", 101);
    let limit = exact.len();
    assert_eq!(over.len(), limit + 1);
    // The larger one listed by its true size, and listed as 1 byte so only the fetched body
    // tells.
    for underreport in [false, true] {
        let peer = Peer::start(
            "IMAP4rev1 MOVE IDLE",
            vec![
                message(1, vec![], exact.clone()),
                message(2, vec![], over.clone()),
            ],
        );
        peer.state().underreport = underreport.then_some(2);
        let home = Home::new(&peer, &format!("max_message_bytes = {limit}\n"));
        let server = home.spawn();
        peer.wait_for("both placements", |s| {
            s.folder(ACCEPTED).len() == 1 && s.folder(FAILED).len() == 1 && s.idling == 1
        });
        server.stop();
        {
            let state = peer.state();
            assert_eq!(state.folder(ACCEPTED)[0].raw, exact, "{underreport}");
            assert_eq!(state.folder(FAILED)[0].raw, over, "{underreport}");
            let fetched = state
                .commands
                .iter()
                .any(|c| c == "UID FETCH 2 (UID BODY.PEEK[])");
            assert_eq!(fetched, underreport, "{:?}", state.commands);
        }
        let (store, source) = home.store(&peer);
        let intakes = store.intakes(&source).unwrap();
        assert_eq!(intakes.len(), 1);
        assert_eq!(intakes[0].raw.as_deref(), Some(exact.as_slice()));
        let failures = store.failures(&source).unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[0].refusal,
            Refusal::TooLarge {
                size: over.len() as u64,
                limit: limit as u64
            }
        );
    }
}

#[test]
fn replies_in_lower_case_still_list_fetch_and_move_the_email() {
    let raw = email("lower", 5);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec!["\\Seen"], raw.clone())],
    );
    peer.state().lowercase = true;
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the email accepted", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    server.stop();
    {
        let state = peer.state();
        assert_eq!(
            state.folder(ACCEPTED),
            [message(2, vec!["\\Seen"], raw.clone())]
        );
        assert!(state.inbox().is_empty());
        assert!(state.violations.is_empty(), "{:?}", state.violations);
    }
    let (store, source) = home.store(&peer);
    let intakes = store.intakes(&source).unwrap();
    assert_eq!(intakes.len(), 1);
    assert_eq!(intakes[0].raw, Some(raw));
}

#[test]
fn a_body_of_another_size_than_listed_is_accepted_but_an_empty_or_cut_one_stays_in_inbox() {
    let (empty, short, long, cut) = (
        email("empty", 5),
        email("short", 5),
        email("long", 5),
        email("cut", 500),
    );
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], empty.clone()),
            message(2, vec![], short.clone()),
            message(3, vec!["\\Seen"], long.clone()),
            message(4, vec![], cut.clone()),
        ],
    );
    // Listed by the stored sizes, served shorter and longer, as Exchange may.
    let shorter = short[..short.len() - 1].to_vec();
    let mut longer = long.clone();
    longer.extend_from_slice(b"extra");
    peer.state().bodies = [(1, Vec::new()), (2, shorter.clone()), (3, longer.clone())].into();
    peer.state().cut_fetch = Some(4);
    let home = Home::new(&peer, "");
    let server = home.spawn();
    // The cut fetch ends the session; the next one finds 1 and 4 deferred.
    peer.wait_for("both mismatched emails and a second session", |s| {
        s.folder(ACCEPTED).len() == 2 && s.logins >= 2 && s.idling == 1
    });
    let log = server.stop();
    assert!(
        log.contains(&format!(
            "INBOX {VALIDITY}/1 stays in INBOX, eligible again after 60s or a restart: \
             cannot fetch the email: the server sent an empty body for an email listed as nonempty"
        )),
        "{log}"
    );
    assert!(
        log.contains(&format!("INBOX {VALIDITY}/4 stays in INBOX")),
        "{log}"
    );
    {
        let state = peer.state();
        // The peer moves the emails it stores; the store keeps the bytes it served.
        assert_eq!(state.folder(ACCEPTED)[0].raw, short);
        assert_eq!(state.folder(ACCEPTED)[1].raw, long);
        assert_eq!(state.folder(ACCEPTED)[1].flags, ["\\Seen"]);
        assert_eq!(
            state.inbox(),
            [
                message(1, vec![], empty.clone()),
                message(4, vec![], cut.clone())
            ]
        );
        assert!(state.folder(FAILED).is_empty());
        assert!(
            state
                .commands
                .iter()
                .all(|c| !c.starts_with("UID MOVE 1 ") && !c.starts_with("UID MOVE 4 ")),
            "{:?}",
            state.commands
        );
    }
    {
        // The exact bytes fetched are durable; nothing of the empty or cut email is.
        let (store, source) = home.store(&peer);
        let raws: Vec<_> = store
            .intakes(&source)
            .unwrap()
            .into_iter()
            .map(|i| i.raw)
            .collect();
        assert_eq!(raws, [Some(shorter.clone()), Some(longer.clone())]);
        assert!(store.failures(&source).unwrap().is_empty());
    }
    // Served whole after a restart, each is accepted once with its exact bytes.
    peer.state().bodies.clear();
    peer.state().cut_fetch = None;
    let server = home.spawn();
    peer.wait_for("the rest", |s| s.folder(ACCEPTED).len() == 4);
    server.stop();
    assert!(peer.state().inbox().is_empty());
    let (store, source) = home.store(&peer);
    let raws: Vec<_> = store
        .intakes(&source)
        .unwrap()
        .into_iter()
        .map(|i| i.raw)
        .collect();
    assert_eq!(raws, [Some(shorter), Some(longer), Some(empty), Some(cut)]);
}

#[test]
fn an_email_gone_before_its_fetch_is_skipped_while_the_next_is_accepted() {
    let gone = email("gone", 10);
    let next = email("next", 10);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], gone), message(2, vec![], next.clone())],
    );
    peer.state().vanish_on_fetch = Some(1);
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the next email accepted", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    let log = server.stop();
    assert!(log.contains("refused to fetch the email"), "{log}");
    {
        let state = peer.state();
        assert_eq!(state.logins, 1);
        assert_eq!(state.folder(ACCEPTED)[0].raw, next);
        assert!(state.folder(FAILED).is_empty());
        assert!(
            !state.commands.iter().any(|c| c.starts_with("UID MOVE 1 ")),
            "{:?}",
            state.commands
        );
    }
    let (store, source) = home.store(&peer);
    let intakes = store.intakes(&source).unwrap();
    assert_eq!(intakes.len(), 1);
    assert_eq!(intakes[0].delivery.uid.get(), 2);
    assert!(store.failures(&source).unwrap().is_empty());
}

#[test]
fn contradictory_size_listings_store_and_move_nothing() {
    for reply in [
        "* 1 FETCH (UID 1 RFC822.SIZE 100001 INTERNALDATE \"17-Jul-1996 02:44:25 -0700\" UID 2)\r\n\
         * 1 FETCH (UID 1 RFC822.SIZE 5)\r\n",
        "* 1 FETCH (UID 1 UID 2 RFC822.SIZE 100001)\r\n",
        "* 1 FETCH (UID 2 RFC822.SIZE 100001 UID 1)\r\n",
        "* 1 FETCH (RFC822.SIZE 5 RFC822.SIZE 100001 UID 1)\r\n",
        "* 1 FETCH (UID 1 RFC822.SIZE 100001)\r\n* 1 FETCH (UID 1 RFC822.SIZE 5)\r\n",
        "* 1 FETCH (UID 1 RFC822.SIZE 5)\r\n* 1 FETCH (UID 1 RFC822.SIZE 100001)\r\n",
    ] {
        let raw = email("listed", 5);
        let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
        peer.state().size_listing_reply = Some(reply);
        let home = Home::new(&peer, "max_message_bytes = 100000\n");
        let server = home.spawn();
        peer.wait_for("a second login or IDLE", |s| s.logins >= 2 || s.idling == 1);
        let log = server.stop();
        assert!(
            log.contains("cannot list INBOX: unexpected server response"),
            "{reply:?}: {log}"
        );
        {
            let state = peer.state();
            assert_eq!(state.inbox(), [message(1, vec![], raw.clone())]);
            assert!(
                state
                    .commands
                    .iter()
                    .all(|c| !c.contains("BODY.PEEK") && !c.contains("MOVE")),
                "{reply:?}: {:?}",
                state.commands
            );
        }
        {
            let (store, source) = home.store(&peer);
            assert!(store.intakes(&source).unwrap().is_empty(), "{reply:?}");
            assert!(store.failures(&source).unwrap().is_empty(), "{reply:?}");
        }
        peer.state().size_listing_reply = None;
        let server = home.spawn();
        peer.wait_for("the email after restart", |s| s.folder(ACCEPTED).len() == 1);
        server.stop();
        assert_eq!(peer.state().folder(ACCEPTED)[0].raw, raw);
    }
}

#[test]
fn contradictory_uids_in_a_body_fetch_refuse_nothing() {
    for reply in [
        &b"* 1 FETCH (UID 1 UID 2 BODY[] {5}\r\n"[..],
        b"* 1 FETCH (UID 2 UID 1 BODY[] {5}\r\n",
        b"* 1 FETCH (UID 1 UID 2 BODY[] {100001}\r\n",
        b"* 1 FETCH (UID 1 BODY[] {5}\r\nother UID 2)\r\n",
        b"* 1 FETCH (UID 2 BODY[] {5}\r\nother UID 1)\r\n",
        b"* 1 FETCH (BODY[] {5}\r\nother UID 1 UID 2)\r\n",
    ] {
        refuses_nothing(reply.to_vec());
    }
}

#[test]
fn an_oversized_literal_of_another_email_refuses_nothing() {
    // A huge BODY[] of another UID.
    refuses_nothing(b"* 99 FETCH (UID 999 BODY[] {100000000}\r\n".to_vec());
}

#[test]
fn an_oversized_literal_before_its_uid_refuses_nothing() {
    refuses_nothing(b"* 1 FETCH (BODY[] {100000000}\r\n".to_vec());
}

#[test]
fn a_body_size_beyond_any_mailbox_of_the_fetched_email_refuses_nothing() {
    // IMAP sizes end at i64::MAX; beyond it, even past u64::MAX, is no verdict on the email.
    for size in [
        "9223372036854775808",
        "18446744073709551615",
        "18446744073709551616",
    ] {
        refuses_nothing(format!("* 1 FETCH (UID 1 BODY[] {{{size}}}\r\n").into_bytes());
    }
}

#[test]
fn a_body_announced_at_the_largest_mailbox_size_is_refused_as_too_large() {
    let raw = email("huge", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    let announced = b"* 1 FETCH (UID 1 BODY[] {9223372036854775807}\r\n".to_vec();
    peer.state().fetch_prelude = Some(announced);
    let home = Home::new(&peer, "max_message_bytes = 100000\n");
    let server = home.spawn();
    peer.wait_for("the email moved to failed after reconnecting", |s| {
        s.folder(FAILED).len() == 1 && s.logins >= 2 && s.idling == 1
    });
    server.stop();
    {
        let state = peer.state();
        assert_eq!(state.folder(FAILED)[0].raw, raw);
        assert!(state.inbox().is_empty());
    }
    let (store, source) = home.store(&peer);
    let failures = store.failures(&source).unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].refusal,
        Refusal::TooLarge {
            size: 9_223_372_036_854_775_807,
            limit: 100_000
        }
    );
}

#[test]
fn body_responses_exceeding_remaining_reply_room_refuse_nothing() {
    // Each response fits separately. After keeping UID 1's body, neither second body fits.
    for (sequence, uid) in [(9, 999), (1, 1)] {
        let mut prelude = b"* 1 FETCH (UID 1 BODY[] {90000}\r\n".to_vec();
        prelude.resize(prelude.len() + 90_000, b'x');
        prelude.extend_from_slice(
            format!(")\r\n* {sequence} FETCH (UID {uid} BODY[] {{90000}}\r\n").as_bytes(),
        );
        refuses_nothing(prelude);
    }
}

#[test]
fn body_suffix_exceeding_remaining_reply_room_refuses_nothing() {
    let mut prelude = b"* 1 FETCH (UID 1 BODY[] {100000}\r\n".to_vec();
    prelude.resize(prelude.len() + 100_000, b'x');
    prelude.extend_from_slice(b" FLAGS (");
    prelude.resize(prelude.len() + 65_536, b'a');
    prelude.extend_from_slice(b"))\r\n");
    refuses_nothing(prelude);
}

#[test]
fn contradictory_uids_before_a_valid_body_refuse_nothing() {
    for reply in [
        "* 1 FETCH (UID 1 UID 2)\r\n",
        "* 1 FETCH (UID 1 INTERNALDATE \"17-Jul-1996 02:44:25 -0700\" UID 2)\r\n",
        "* 1 FETCH (UID 1 X \"open UID 2)\r\n",
    ] {
        fetch_protocol_error_leaves_mail_in_inbox(|state| {
            state.fetch_noise = Some(reply.as_bytes().to_vec());
        });
    }
}

#[test]
fn contradictory_bodies_store_nothing() {
    fetch_protocol_error_leaves_mail_in_inbox(|state| {
        state.fetch_noise = Some(b"* 9 FETCH (UID 1 BODY[] {5}\r\nother)\r\n".to_vec());
    });
}

#[test]
fn a_body_inside_a_nonsync_literal_is_not_stored() {
    fetch_protocol_error_leaves_mail_in_inbox(|state| {
        state.fetch_noise = Some(
            b"* LIST () \"/\" {37+}\r\n* 1 FETCH (UID 1 BODY[] {5}\r\nother)\r\n\r\n".to_vec(),
        );
    });
}

#[test]
fn a_body_inside_a_literal_of_a_malformed_line_is_not_stored() {
    fetch_protocol_error_leaves_mail_in_inbox(|state| {
        state.fetch_noise = Some(
            b" * 9 FETCH (UID 9 BODY[] {37}\r\n* 1 FETCH (UID 1 BODY[] {5}\r\nother)\r\n)\r\n"
                .to_vec(),
        );
    });
}

#[test]
fn a_signed_size_refuses_nothing() {
    let raw = email("listed", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().size_listing_reply = Some("* 1 FETCH (UID 1 RFC822.SIZE +100001)\r\n");
    let home = Home::new(&peer, "max_message_bytes = 100000\n");
    let server = home.spawn();
    peer.wait_for("IDLE", |s| s.idling == 1);
    server.stop();
    assert_eq!(peer.state().inbox(), [message(1, vec![], raw)]);
    let (store, source) = home.store(&peer);
    assert!(store.failures(&source).unwrap().is_empty());
}

/// The fetch of UID 1 is answered by `prelude` only: the email stays transient, never refused.
fn refuses_nothing(prelude: Vec<u8>) {
    fetch_protocol_error_leaves_mail_in_inbox(|state| state.fetch_prelude = Some(prelude));
}

fn fetch_protocol_error_leaves_mail_in_inbox(configure: impl FnOnce(&mut State)) {
    let raw = email("innocent", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    configure(&mut peer.state());
    let home = Home::new(&peer, "max_message_bytes = 100000\n");
    let server = home.spawn();
    // After a protocol error, the next session finds the email deferred.
    peer.wait_for("IDLE", |s| s.idling == 1);
    let log = server.stop();
    assert!(
        log.contains(
            "stays in INBOX, eligible again after 60s or a restart: cannot fetch the email: \
             unexpected server response"
        ),
        "{log}"
    );
    {
        let state = peer.state();
        assert!(state.logins >= 2);
        assert_eq!(state.inbox(), [message(1, vec![], raw.clone())]);
        assert!(state.folder(FAILED).is_empty());
        assert!(state.commands.iter().all(|c| !c.contains("MOVE")));
    }
    {
        let (store, source) = home.store(&peer);
        assert!(store.failures(&source).unwrap().is_empty());
        assert!(store.intakes(&source).unwrap().is_empty());
    }
    peer.state().fetch_prelude = None;
    let server = home.spawn();
    peer.wait_for("the email after restart", |s| s.folder(ACCEPTED).len() == 1);
    server.stop();
    assert_eq!(peer.state().folder(ACCEPTED)[0].raw, raw);
}

#[test]
fn a_line_without_end_refuses_nothing() {
    refuses_nothing(vec![b'x'; 2 * 1024 * 1024]);
}

#[test]
fn other_fetch_lines_are_not_kept_so_the_body_still_fits() {
    // Each line within the limit, together far beyond what a body fetch may keep.
    let mut noise = Vec::new();
    for _ in 0..5 {
        noise.extend_from_slice(b"* 9 FETCH (UID 999 BODY[] {90000}\r\n");
        noise.resize(noise.len() + 90_000, b'x');
        noise.extend_from_slice(b")\r\n");
    }
    let raw = email("wanted", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().fetch_noise = Some(noise);
    let home = Home::new(&peer, "max_message_bytes = 100000\n");
    let server = home.spawn();
    peer.wait_for("the email", |s| s.folder(ACCEPTED).len() == 1);
    server.stop();
    let state = peer.state();
    assert!(state.fetch_noise.is_none());
    assert_eq!(state.folder(ACCEPTED)[0].raw, raw);
    assert_eq!(state.logins, 1);
    drop(state);

    let (store, source) = home.store(&peer);
    let intakes = store.intakes(&source).unwrap();
    assert_eq!(intakes.len(), 1);
    assert_eq!(intakes[0].raw, Some(raw));
}

#[test]
fn a_reply_of_too_many_lines_ends_the_session_and_moves_nothing() {
    // Tiny lines, 1.8 MB in all, but each kept line costs its bookkeeping too.
    let noise = b"* OK\r\n".repeat(300_000);
    let raw = email("listed", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().search_noise = Some(noise);
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the email on the next session", |s| {
        s.folder(ACCEPTED).len() == 1 && s.logins == 2
    });
    let log = server.stop();
    assert!(
        log.contains("mailbox: cannot list INBOX: unexpected server response; reconnecting"),
        "{log}"
    );
    let state = peer.state();
    // The flooded session moved and fetched nothing.
    let second = state
        .commands
        .iter()
        .rposition(|c| c == "CAPABILITY")
        .unwrap();
    assert!(
        state.commands[..second]
            .iter()
            .all(|c| !c.contains("FETCH") && !c.contains("MOVE")),
        "{:?}",
        state.commands
    );
    assert_eq!(state.folder(ACCEPTED)[0].raw, raw);
}

#[test]
fn a_session_that_listed_inbox_resets_the_reconnect_delay() {
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    peer.state().drop_idles = 2;
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a third session in IDLE", |s| {
        s.logins == 3 && s.idling == 1
    });
    let log = server.stop();
    // Each session listed INBOX before the server dropped it, so neither delay grew.
    assert_eq!(log.matches("; reconnecting in 1s").count(), 2, "{log}");
    assert!(!log.contains("reconnecting in 2s"), "{log}");
}

#[test]
fn a_refused_idle_falls_back_to_polling_without_rescanning_at_once() {
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    peer.state().refuse_idle = true;
    let home = Home::new(&peer, "poll_secs = 3600\n");
    let server = home.spawn();
    peer.wait_for("the refused IDLE", |s| {
        s.commands.iter().any(|c| c == "IDLE")
    });
    sleep(Duration::from_secs(2));
    let searches = |s: &State| s.commands.iter().filter(|c| *c == "UID SEARCH ALL").count();
    assert_eq!(searches(&peer.state()), 1);
    // Shutdown ends the long poll at once.
    server.stop();
    let state = peer.state();
    assert_eq!(searches(&state), 1, "{:?}", state.commands);
    assert_eq!(state.logins, 1);
}

#[test]
fn without_idle_shutdown_ends_a_long_poll_at_once() {
    let peer = Peer::start("IMAP4rev1 MOVE", vec![]);
    let home = Home::new(&peer, "poll_secs = 3600\n");
    let server = home.spawn();
    peer.wait_for("the first scan", |s| {
        s.commands.iter().any(|c| c == "UID SEARCH ALL")
    });
    // `stop` fails unless the service exits within 5 s.
    server.stop();
}

#[test]
fn refused_credentials_are_logged_redacted_and_retried_ever_later() {
    const WRONG: &str = "SENTINEL-wrong-55e1";
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    let home = Home::new(&peer, "");
    fs::write(home.path("password"), format!("{WRONG}\n")).unwrap();
    let server = home.spawn();
    peer.wait_for("four logins", |s| s.login_times.len() >= 4);
    let log = server.stop();
    let times = peer.state().login_times.clone();
    // The delays are at least 1 s, then 2 s, then 4 s.
    assert!(times[1] - times[0] >= Duration::from_secs(1), "{times:?}");
    assert!(times[2] - times[1] >= Duration::from_secs(2), "{times:?}");
    assert!(times[3] - times[2] >= Duration::from_secs(4), "{times:?}");
    assert!(
        log.contains("mailbox: the server refused the credentials; reconnecting in 1s"),
        "{log}"
    );
    assert!(
        log.contains("mailbox: the server refused the credentials; reconnecting in 2s"),
        "{log}"
    );
    assert!(
        log.contains("mailbox: the server refused the credentials; reconnecting in 4s"),
        "{log}"
    );
    assert!(!log.contains(WRONG), "{log}");
    let state = peer.state();
    assert_eq!(state.logins, 0);
    assert!(state.commands.iter().all(|c| !c.contains("SELECT")));
}

#[test]
fn a_server_disabling_login_never_receives_the_password() {
    let peer = Peer::start("IMAP4rev1 MOVE IDLE LOGINDISABLED", vec![]);
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a second session", |s| {
        s.commands.iter().filter(|c| *c == "CAPABILITY").count() >= 2
    });
    let log = server.stop();
    assert!(
        log.contains("does not support LOGIN over TLS; nothing is moved"),
        "{log}"
    );
    let state = peer.state();
    assert!(state.login_times.is_empty(), "{:?}", state.commands);
    assert!(state.commands.iter().all(|c| c == "CAPABILITY"));
}

#[test]
fn a_lowercase_ok_greeting_allows_login_and_acceptance() {
    let raw = email("greeting", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().greeting = Some("* ok ready\r\n");
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a move or a reconnect", |s| {
        !s.folder(ACCEPTED).is_empty() || s.greeted >= 2
    });
    let log = server.stop();

    let state = peer.state();
    assert_eq!(state.logins, 1, "{log}");
    assert!(state.inbox().is_empty());
    assert_eq!(state.folder(ACCEPTED)[0].raw, raw);
    drop(state);
    let (store, source) = home.store(&peer);
    assert_eq!(store.intakes(&source).unwrap()[0].raw, Some(raw));
}

#[test]
fn an_okay_greeting_closes_the_session_before_any_command() {
    let raw = email("greeting", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().greeting = Some("* OKAY ready\r\n");
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a reconnect or a command", |s| {
        s.greeted >= 2 || !s.commands.is_empty()
    });
    let log = server.stop();

    let state = peer.state();
    assert!(state.commands.is_empty(), "{:?}", state.commands);
    assert_eq!(state.inbox(), [message(1, vec![], raw)]);
    assert!(
        log.contains("mailbox: cannot connect: unexpected server response; reconnecting"),
        "{log}"
    );
}

#[test]
fn an_invalid_uidvalidity_in_the_greeting_ends_the_session_before_login() {
    let raw = email("greeting", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().greeting = Some("* OK [UIDVALIDITYX 1] hello\r\n");
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a second connection", |s| s.greeted >= 2);
    let log = server.stop();
    assert!(
        log.contains("mailbox: cannot connect: unexpected server response; reconnecting"),
        "{log}"
    );
    let state = peer.state();
    assert!(state.commands.is_empty(), "{:?}", state.commands);
    assert_eq!(state.inbox(), [message(1, vec![], raw)]);
}

#[test]
fn a_uidvalidity_from_the_greeting_must_agree_with_select() {
    let raw = email("greeting", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().greeting = Some("* OK [UIDVALIDITY 1] hello\r\n");
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a second connection", |s| s.greeted >= 2);
    let log = server.stop();
    assert!(
        log.contains("mailbox: cannot select INBOX: unexpected server response; reconnecting"),
        "{log}"
    );
    let state = peer.state();
    assert!(
        !state
            .commands
            .iter()
            .any(|command| command.starts_with("UID "))
    );
    assert_eq!(state.inbox(), [message(1, vec![], raw)]);
}

#[test]
fn a_login_answered_bad_is_an_unexpected_response() {
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    peer.state().login_bad = true;
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a second login", |s| s.login_times.len() >= 2);
    let log = server.stop();
    assert!(
        log.contains("mailbox: cannot log in: unexpected server response; reconnecting"),
        "{log}"
    );
    assert!(!log.contains("refused the credentials"), "{log}");
    assert!(peer.state().commands.iter().all(|c| !c.contains("SELECT")));
}

#[test]
fn startup_refuses_an_unusable_password_or_ca_file() {
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    let home = Home::new(&peer, "");
    let refused = |expected: &str| {
        let out = wait(home.spawn().0.take().unwrap());
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let log = String::from_utf8(out.stderr).unwrap();
        assert!(log.contains(expected), "{log}");
        assert!(!log.contains(PASSWORD), "{log}");
    };
    let invalid = "`password_file` must hold one line of printable ASCII";
    for password in [&b""[..], format!("{PASSWORD}\u{e9}\n").as_bytes()] {
        fs::write(home.path("password"), password).unwrap();
        refused(invalid);
    }
    fs::remove_file(home.path("password")).unwrap();
    refused("mailbox: cannot read `password_file`: ");

    fs::write(home.path("password"), format!("{PASSWORD}\n")).unwrap();
    fs::set_permissions(home.path("password"), fs::Permissions::from_mode(0o600)).unwrap();
    let ca = |path: &Path| format!("ca_file = \"{}\"\n", path.display());
    home.configure(&peer, &ca(&home.path("missing.pem")));
    refused("mailbox: cannot read `ca_file`: ");
    fs::write(home.path("not.pem"), "not a certificate\n").unwrap();
    home.configure(&peer, &ca(&home.path("not.pem")));
    refused("`ca_file` holds no valid PEM certificate");

    let state = peer.state();
    assert!(state.commands.is_empty(), "{:?}", state.commands);
}

#[test]
fn without_a_uidvalidity_no_email_is_read_or_touched() {
    let raw = email("kept", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().omit_validity = true;
    let home = Home::new(&peer, "");
    let server = home.spawn();
    // A second login follows the first session's logged end.
    peer.wait_for("a second login", |s| s.logins >= 2);
    let log = server.stop();
    assert!(
        log.contains("cannot select INBOX: unexpected server response"),
        "{log}"
    );
    let state = peer.state();
    assert_eq!(state.inbox(), [message(1, vec![], raw)]);
    assert!(
        state
            .commands
            .iter()
            .all(|c| !c.contains("FETCH") && !c.contains("MOVE") && !c.contains("SEARCH")),
        "{:?}",
        state.commands
    );
}

#[test]
fn an_unchanged_uidvalidity_during_fetch_keeps_the_session() {
    let raw = email("unchanged", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().fetch_noise =
        Some(format!("* OK [UIDVALIDITY {VALIDITY}] unchanged\r\n").into_bytes());
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a completed move or reconnect", |s| {
        s.idling == 1 || s.logins > 1
    });
    let log = server.stop();
    let state = peer.state();
    assert_eq!(state.logins, 1, "{log}");
    assert_eq!(
        state
            .commands
            .iter()
            .filter(|c| c.contains("BODY.PEEK"))
            .count(),
        1,
        "{:?}",
        state.commands
    );
    assert_eq!(state.folder(ACCEPTED)[0].raw, raw);
}

#[test]
fn a_new_uidvalidity_mid_session_voids_the_fetched_email_before_any_move() {
    uidvalidity_during_fetch("* OK [UidValidity 4000000001] INBOX recreated\r\n");
}

#[test]
fn an_invalid_uidvalidity_mid_session_voids_the_fetched_email_before_any_move() {
    uidvalidity_during_fetch("* OK [UIDVALIDITY bogus] INBOX recreated\r\n");
}

#[test]
fn a_new_uidvalidity_during_idle_ends_the_session() {
    uidvalidity_during_idle("* OK [UIDVALIDITY 2] x\r\n");
}

#[test]
fn an_invalid_uidvalidity_during_idle_ends_the_session() {
    uidvalidity_during_idle("* OK [UIDVALIDITY bogus] x\r\n");
}

fn uidvalidity_during_idle(reply: &'static str) {
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    peer.state().idle_noise = Some(reply);
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a reconnect", |s| s.logins == 2);
    let log = server.stop();
    assert!(
        log.contains("mailbox: cannot wait for new mail: unexpected server response; reconnecting"),
        "{log}"
    );
    let state = peer.state();
    // No DONE: the next command logs in anew.
    let idle = state.commands.iter().position(|c| c == "IDLE").unwrap();
    assert_eq!(
        state.commands[idle + 1],
        "CAPABILITY",
        "{:?}",
        state.commands
    );
}

fn uidvalidity_during_fetch(reply: &'static str) {
    let raw = email("revalidated", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().revalidate_on_fetch = Some((RECREATED_VALIDITY, reply));
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the email under the new UIDVALIDITY", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    let log = server.stop();
    assert!(
        log.contains(&format!(
            "INBOX {VALIDITY}/1 stays in INBOX, eligible again after 60s or a restart: cannot \
             fetch the email: unexpected server response"
        )),
        "{log}"
    );
    {
        let state = peer.state();
        // Nothing follows the voided fetch on its session: the next command logs in anew.
        let fetched = state
            .commands
            .iter()
            .position(|c| c.contains("BODY.PEEK"))
            .unwrap();
        assert_eq!(
            state.commands[fetched + 1],
            "CAPABILITY",
            "{:?}",
            state.commands
        );
        assert_eq!(state.folder(ACCEPTED)[0].raw, raw);
    }
    let (store, source) = home.store(&peer);
    let intakes = store.intakes(&source).unwrap();
    assert_eq!(intakes.len(), 1);
    assert_eq!(intakes[0].delivery.validity.get(), RECREATED_VALIDITY);
}

const RECREATED_VALIDITY: u32 = 4_000_000_001;

#[test]
fn after_a_new_uidvalidity_a_reused_uid_is_never_moved_on_the_old_outcome() {
    reused_uid_after_select(None, false);
}

#[test]
fn conflicting_select_uidvalidities_end_the_session_without_touching_mail() {
    reused_uid_after_select(
        Some(format!(
            "* OK [uidvalidity {VALIDITY}]\r\n* OK [UIDVALIDITY {RECREATED_VALIDITY}]\r\n"
        )),
        true,
    );
}

#[test]
fn equal_select_uidvalidities_do_not_end_the_session() {
    reused_uid_after_select(
        Some(format!(
            "* OK [uidvalidity {RECREATED_VALIDITY}]\r\n* OK [UIDVALIDITY {RECREATED_VALIDITY}]\r\n"
        )),
        false,
    );
}

#[test]
fn select_uidvalidity_with_trailing_space_ends_the_session() {
    reused_uid_after_select(
        Some(format!(
            "* OK [uidvalidity {VALIDITY}]\r\n* OK [UIDVALIDITY {RECREATED_VALIDITY} ]\r\n"
        )),
        true,
    );
}

#[test]
fn select_uidvalidity_with_nondigits_after_a_valid_code_ends_the_session() {
    reused_uid_after_select(
        Some(format!(
            "* OK [uidvalidity {VALIDITY}]\r\n* OK [UIDVALIDITY bogus]\r\n"
        )),
        true,
    );
}

#[test]
fn select_uidvalidity_with_nondigits_before_a_valid_code_ends_the_session() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY bogus]\r\n* OK [uidvalidity {VALIDITY}]\r\n"
        )),
        true,
    );
}

#[test]
fn select_uidvalidity_with_quote_after_code_name_ends_the_session() {
    reused_uid_after_select(
        Some(format!(
            "* OK [uidvalidity {VALIDITY}]\r\n* OK [UIDVALIDITY\" {RECREATED_VALIDITY}]\r\n"
        )),
        true,
    );
}

#[test]
fn select_uidvalidity_with_backslash_after_code_name_ends_the_session() {
    reused_uid_after_select(
        Some(format!(
            "* OK [uidvalidity {VALIDITY}]\r\n* OK [UIDVALIDITY\\ {RECREATED_VALIDITY}]\r\n"
        )),
        true,
    );
}

#[test]
fn select_status_text_ending_like_a_literal_hides_no_new_uidvalidity() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {VALIDITY}] valid\r\n* OK progress {{1}}\r\n\
             * OK [UIDVALIDITY {RECREATED_VALIDITY}] recreated\r\n"
        )),
        true,
    );
}

#[test]
fn select_rejects_even_a_well_formed_list_literal_before_scanning() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {RECREATED_VALIDITY}] recreated\r\n* LIST () \"/\" {{1}}\r\nx\r\n"
        )),
        true,
    );
}

#[test]
fn a_select_exists_literal_hides_no_new_uidvalidity() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {VALIDITY}] valid\r\n* 1 EXISTS {{1}}\r\n\
             * OK [UIDVALIDITY {RECREATED_VALIDITY}] recreated\r\n"
        )),
        true,
    );
}

#[test]
fn select_rejects_a_literal_on_exists_before_scanning() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {RECREATED_VALIDITY}] recreated\r\n* 1 EXISTS {{1}}\r\nx\r\n"
        )),
        true,
    );
}

#[test]
fn select_rejects_a_list_literal_with_invalid_flags_before_scanning() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {RECREATED_VALIDITY}] recreated\r\n* LIST (invalid) \"/\" {{1}}\r\nx\r\n"
        )),
        true,
    );
}

#[test]
fn select_rejects_an_unrequested_fetch_section_literal_before_scanning() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {RECREATED_VALIDITY}] recreated\r\n* 1 FETCH (BODY[BOGUS] {{1}}\r\nx)\r\n"
        )),
        true,
    );
}

#[test]
fn select_uidvalidity_text_ending_like_a_literal_hides_no_new_uidvalidity() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {VALIDITY}] valid {{0}}\r\n\
             * OK [UIDVALIDITY {RECREATED_VALIDITY}] recreated\r\n"
        )),
        true,
    );
}

#[test]
fn a_bare_line_feed_in_a_select_line_hides_no_new_uidvalidity() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {VALIDITY}] valid\r\n\
             * OK progress\n* OK [UIDVALIDITY {RECREATED_VALIDITY}] x\r\n"
        )),
        true,
    );
}

#[test]
fn a_bare_carriage_return_in_a_select_line_hides_no_new_uidvalidity() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {VALIDITY}] valid\r\n\
             * OK progress\r* OK [UIDVALIDITY {RECREATED_VALIDITY}] x\r\n"
        )),
        true,
    );
}

#[test]
fn select_uidvalidity_with_a_leading_zero_ends_the_session() {
    reused_uid_after_select(
        Some(format!(
            "* OK [UIDVALIDITY {VALIDITY}] valid\r\n* OK [UIDVALIDITY 0{VALIDITY}] invalid\r\n"
        )),
        true,
    );
}

#[test]
fn changed_uidvalidity_behind_the_size_reply_prevents_a_move_on_the_old_outcome() {
    reused_uid_after_sizes(format!(
        "* OK [UIDVALIDITY {RECREATED_VALIDITY}] recreated\r\n"
    ));
}

#[test]
fn an_exists_literal_behind_the_size_reply_hides_no_new_uidvalidity() {
    reused_uid_after_sizes(format!(
        "* 1 EXISTS {{1}}\r\n* OK [UIDVALIDITY {RECREATED_VALIDITY}] recreated\r\n"
    ));
}

#[test]
fn an_exists_literal_behind_the_size_reply_requires_a_new_session() {
    let raw = email("listed", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(7, vec![], raw.clone())]);
    let notice = "* 1 EXISTS {1}\r\nx\r\n".to_owned();
    peer.state().recreate_after_sizes = Some((message(7, vec![], raw.clone()), notice));
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the email moved", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    let log = server.stop();
    {
        let state = peer.state();
        let commands = &state.commands;
        let sizes = commands
            .iter()
            .position(|c| c == "UID FETCH 1:* (UID RFC822.SIZE)")
            .unwrap();
        assert_eq!(commands[sizes + 1], "CAPABILITY", "{commands:?}");
        assert_eq!(state.logins, 2, "{log}");
        assert_eq!(state.folder(ACCEPTED)[0].raw, raw);
    }
    let (store, source) = home.store(&peer);
    let intakes = store.intakes(&source).unwrap();
    assert_eq!(intakes.len(), 1);
    assert_eq!(intakes[0].delivery.validity.get(), RECREATED_VALIDITY);
    assert_eq!(intakes[0].raw, Some(raw));
}

#[test]
fn invalid_uidvalidity_behind_the_size_reply_prevents_a_move_on_the_old_outcome() {
    reused_uid_after_sizes("* OK [UIDVALIDITYX 2] invalid\r\n".to_owned());
}

#[test]
fn changed_uidvalidity_in_the_tagged_size_reply_prevents_a_move_on_the_old_outcome() {
    reused_uid_after_sizes(format!("TAGGED OK [UIDVALIDITY {RECREATED_VALIDITY}] done"));
}

#[test]
fn stray_tagged_uidvalidity_behind_the_size_reply_prevents_a_move_on_the_old_outcome() {
    reused_uid_after_sizes(format!("h7 OK [UIDVALIDITY {RECREATED_VALIDITY}] done\r\n"));
}

#[test]
fn continuation_uidvalidity_behind_the_size_reply_prevents_a_move_on_the_old_outcome() {
    reused_uid_after_sizes(format!("+ [UIDVALIDITY {RECREATED_VALIDITY}] go\r\n"));
}

#[test]
fn status_uidvalidity_behind_the_size_reply_prevents_a_move_on_the_old_outcome() {
    reused_uid_after_sizes(format!(
        "* STATUS INBOX (UIDVALIDITY {RECREATED_VALIDITY})\r\n"
    ));
}

#[test]
fn a_leading_space_before_uidvalidity_prevents_a_move_on_the_old_outcome() {
    reused_uid_after_sizes(format!(" * OK [UIDVALIDITY {RECREATED_VALIDITY}] x\r\n"));
}

#[test]
fn a_blank_before_the_uidvalidity_code_name_prevents_a_move_on_the_old_outcome() {
    reused_uid_after_sizes(format!("* OK [ UIDVALIDITY {RECREATED_VALIDITY}] x\r\n"));
}

fn reused_uid_after_sizes(notice: String) {
    let (home, peer, old) = killed_at_held_move();
    let new = email("new", 5);
    let restart = {
        let mut state = peer.state();
        state.hold_moves = false;
        state.recreate_after_sizes = Some((message(7, vec![], new.clone()), notice));
        state.commands.len()
    };
    let server = home.spawn();
    peer.wait_for("the replacement email moved", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    let log = server.stop();
    {
        let state = peer.state();
        let commands = &state.commands[restart..];
        let sizes = commands
            .iter()
            .position(|c| c == "UID FETCH 1:* (UID RFC822.SIZE)")
            .unwrap();
        assert_eq!(commands[sizes + 1], "CAPABILITY", "{commands:?}");
        assert_eq!(state.logins, 3, "{log}");
    }
    assert_reused_uid_accepted(&home, &peer, old, new);
}

fn killed_at_held_move() -> (Home, Peer, Vec<u8>) {
    let old = email("old", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(7, vec![], old.clone())]);
    peer.state().hold_moves = true;
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the held MOVE", |s| s.held_moves == [7]);
    server.kill();
    (home, peer, old)
}

fn reused_uid_after_select(validity_reply: Option<String>, rejected: bool) {
    let (home, peer, old) = killed_at_held_move();

    // INBOX is recreated: a new UIDVALIDITY, and UID 7 is now another email.
    let new = email("new", 5);
    let restart = {
        let mut state = peer.state();
        state.hold_moves = false;
        state.validity = RECREATED_VALIDITY;
        state.select_validity_reply = validity_reply;
        state
            .folders
            .insert("INBOX".to_owned(), vec![message(7, vec![], new.clone())]);
        state.commands.len()
    };
    let server = home.spawn();
    peer.wait_for("the new email", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    let log = server.stop();
    let state = peer.state();
    let commands = &state.commands[restart..];
    if rejected {
        let select = commands.iter().position(|c| c == "SELECT INBOX").unwrap();
        assert_eq!(
            commands[select + 1],
            "CAPABILITY",
            "{} logins after restart; commands: {commands:?}",
            state.logins - 1
        );
        assert!(
            log.contains("cannot select INBOX: unexpected server response"),
            "{log}"
        );
        assert_eq!(state.logins, 3);
    } else {
        assert_eq!(state.logins, 2, "{log}");
    }
    drop(state);
    assert_reused_uid_accepted(&home, &peer, old, new);
}

fn assert_reused_uid_accepted(home: &Home, peer: &Peer, old: Vec<u8>, new: Vec<u8>) {
    let state = peer.state();
    assert_eq!(state.folder(ACCEPTED)[0].raw, new);
    let fetches = state
        .commands
        .iter()
        .filter(|c| *c == "UID FETCH 7 (UID BODY.PEEK[])")
        .count();
    assert_eq!(fetches, 2, "moved on the old outcome: {:?}", state.commands);
    drop(state);
    let (store, source) = home.store(peer);
    let stored: Vec<_> = store
        .intakes(&source)
        .unwrap()
        .into_iter()
        .map(|i| (i.delivery.validity.get(), i.delivery.uid.get(), i.raw))
        .collect();
    assert_eq!(
        stored,
        [(VALIDITY, 7, Some(old)), (RECREATED_VALIDITY, 7, Some(new))]
    );
}

#[test]
fn killed_at_the_move_the_email_is_already_durable_and_a_restart_only_moves_it() {
    let raw = email("durable", 50);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(7, vec!["\\Seen"], raw.clone())],
    );
    peer.state().hold_moves = true;
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the held MOVE", |s| s.held_moves == [7]);
    server.kill();

    // The MOVE never happened, yet the bytes and pending Intake are durable.
    assert_eq!(
        peer.state().inbox(),
        [message(7, vec!["\\Seen"], raw.clone())]
    );
    let (intake, run) = {
        let (store, source) = home.store(&peer);
        let intakes = store.intakes(&source).unwrap();
        assert_eq!(intakes.len(), 1);
        assert_eq!(
            (intakes[0].raw.as_deref(), intakes[0].category),
            (Some(raw.as_slice()), Category::Er)
        );
        assert_eq!(intakes[0].delivery.validity.get(), VALIDITY);
        assert_ne!(intakes[0].id.to_string(), intakes[0].run.to_string());
        (intakes[0].id, intakes[0].run)
    };

    let fetches = |s: &State| {
        s.commands
            .iter()
            .filter(|c| c.contains("BODY.PEEK"))
            .count()
    };
    let fetched_before = fetches(&peer.state());
    peer.state().hold_moves = false;
    let server = home.spawn();
    // Idle again: the move's reply is read and logged.
    peer.wait_for("the move after restart", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    let log = server.stop();
    assert!(
        log.contains(&format!(
            "accepted: Intake {intake} (run {run}), Category ER"
        )),
        "{log}"
    );
    let state = peer.state();
    assert_eq!(fetches(&state), fetched_before, "fetched again");
    assert_eq!(state.folder(ACCEPTED)[0].flags, ["\\Seen"]);
    assert_eq!(state.folder(ACCEPTED)[0].raw, raw);
    assert!(state.violations.is_empty(), "{:?}", state.violations);
    drop(state);
    let (store, source) = home.store(&peer);
    let intakes = store.intakes(&source).unwrap();
    assert_eq!(intakes.len(), 1, "a second Intake for the same delivery");
    assert_eq!((intakes[0].id, intakes[0].run), (intake, run));
}

#[test]
fn a_repeat_is_durable_before_move_and_restart_does_not_fetch_it_again() {
    let first = email("durable-repeat", 5);
    let repeat = email("durable-repeat", 8);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], first.clone())],
    );
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the first delivery moved", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    peer.state().hold_moves = true;
    let uid = peer.deliver(repeat.clone(), vec![]);
    peer.wait_for("the repeat's held MOVE", |s| s.held_moves == [uid]);
    let log = server.kill();

    let delivery = MailDelivery {
        validity: UidValidity::new(VALIDITY).unwrap(),
        uid: Uid::new(uid).unwrap(),
    };
    {
        let (store, source) = home.store(&peer);
        let intakes = store.intakes(&source).unwrap();
        assert_eq!(intakes.len(), 1);
        assert_eq!(intakes[0].raw, Some(first));
        assert!(
            log.contains(&format!(
                "INBOX {VALIDITY}/1 accepted: Intake {} (run {})",
                intakes[0].id, intakes[0].run
            )),
            "{log}"
        );
        assert_eq!(
            store.recorded(&source, delivery).unwrap(),
            Some(Recorded::Accepted {
                intake: intakes[0].id,
                run: intakes[0].run,
                category: Category::Er,
                repeat: true,
            })
        );
    }

    let restart = {
        let mut state = peer.state();
        assert_eq!(state.inbox(), [message(uid, vec![], repeat.clone())]);
        state.hold_moves = false;
        state.commands.len()
    };
    let server = home.spawn();
    peer.wait_for("the repeat moved after restart", |s| {
        s.folder(ACCEPTED).len() == 2 && s.idling == 1
    });
    server.stop();
    let state = peer.state();
    let commands = &state.commands[restart..];
    assert!(
        commands.iter().all(|c| !c.contains("BODY.PEEK")),
        "fetched the recorded repeat again: {commands:?}"
    );
    assert_eq!(state.folder(ACCEPTED)[1].raw, repeat);
}

#[test]
fn disconnect_before_move_reconciles_then_only_moves_the_outstanding_delivery() {
    reconcile_move(DropMove::Before);
}

#[test]
fn disconnect_after_move_reconciles_without_a_second_move() {
    reconcile_move(DropMove::After);
}

fn reconcile_move(disconnect: DropMove) {
    let raw =
        b"Message-ID: <uncertain@example.test>\r\nContent-Type: application/pdf\r\n\r\n%PDF-original"
            .to_vec();
    let other = email("unrelated", 5);
    let other_id = IntakeId::derive(&other);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec!["\\Seen", "\\Flagged"], raw.clone()),
            message(2, vec![], other),
        ],
    );
    peer.state().drop_move = Some(disconnect);
    let home = Home::new(&peer, "");
    let log_path = home.path("before-restart.log");
    let server = Running(Some(
        home.command()
            .stderr(fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
    ));
    // Other mail advances on the live service's next session; only UID 1's MOVE is uncertain.
    peer.wait_for("a live rescan after the lost reply", |s| {
        s.logins >= 2 && s.idling == 1 && s.folder(ACCEPTED).iter().any(|m| m.flags.is_empty())
    });
    let extracted = format!("Intake {} extracted 1 Document(s):", IntakeId::derive(&raw));
    let failed = format!("Intake {other_id} failed (run ");
    // Snapshot both Intakes after their extraction outcomes are durable.
    wait_for_log(&log_path, |log| {
        log.contains(&extracted) && log.contains(&failed)
    });
    server.stop();
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(
        !log.contains(SECRET) && !log.contains(PASSWORD),
        "first process log leaked mail content or credentials"
    );
    let moves = |s: &State| {
        s.commands
            .iter()
            .filter(|c| c.starts_with("UID MOVE 1 "))
            .count()
    };
    let fetches = |s: &State| {
        s.commands
            .iter()
            .filter(|c| *c == "UID FETCH 1 (UID BODY.PEEK[])")
            .count()
    };
    {
        let state = peer.state();
        assert_eq!(moves(&state), 1);
        assert_eq!(fetches(&state), 1);
        if disconnect == DropMove::Before {
            assert_eq!(
                state.inbox(),
                [message(1, vec!["\\Seen", "\\Flagged"], raw.clone())]
            );
        } else {
            assert!(state.inbox().is_empty());
        }
    }
    let initial = {
        let (store, source) = home.store(&peer);
        store.intakes(&source).unwrap()
    };
    assert_eq!(initial.len(), 2);
    assert_eq!(initial[0].raw, None);
    assert_eq!(initial[0].state, IntakeState::Extracted);
    let uncertain = format!(
        "INBOX {VALIDITY}/1: Intake {} is recorded, but MOVE outcome is uncertain: \
                             cannot move the email: closed by the server; if still in INBOX, \
                             eligible again after 60s or a restart",
        initial[0].id
    );
    assert!(log.contains(&uncertain), "{log}");
    assert!(
        !log.contains(&format!("INBOX {VALIDITY}/1 stays in INBOX")),
        "{log}"
    );
    println!(
        "{}",
        log.lines().find(|line| line.contains(&uncertain)).unwrap()
    );

    // Restart skips the deferral. It must not issue even a no-op MOVE for an absent delivery.
    let restart = peer.state().commands.len();
    let server = home.spawn();
    peer.wait_for("a rescan after restart", |s| {
        s.logins >= 3 && s.inbox().is_empty() && s.idling == 1
    });
    let log = server.stop();
    if disconnect == DropMove::Before {
        let intake = &initial[0];
        let accepted = format!(
            "INBOX {VALIDITY}/1 accepted: Intake {} (run {}), Category ER",
            intake.id, intake.run
        );
        assert!(log.contains(&accepted), "{log}");
        assert!(!log.contains("pending"), "{log}");
    }
    {
        let state = peer.state();
        let retried: Vec<_> = state.commands[restart..]
            .iter()
            .filter(|c| c.contains("BODY.PEEK") || c.starts_with("UID MOVE"))
            .map(String::as_str)
            .collect();
        if disconnect == DropMove::Before {
            assert_eq!(retried, [format!("UID MOVE 1 \"{ACCEPTED}\"")]);
        } else {
            assert!(retried.is_empty(), "{retried:?}");
        }
        assert_eq!(state.folder(ACCEPTED).len(), 2);
        let moved = state
            .folder(ACCEPTED)
            .iter()
            .find(|m| m.raw == raw)
            .unwrap();
        assert_eq!(moved.flags, ["\\Seen", "\\Flagged"]);
        assert!(state.folder(FAILED).is_empty());
        assert!(state.violations.is_empty(), "{:?}", state.violations);
    }
    let (store, source) = home.store(&peer);
    let after = store.intakes(&source).unwrap();
    assert_eq!(after, initial);
}

#[test]
fn a_lost_move_reply_still_names_the_repeat_delivery() {
    let first = email("repeat-move", 5);
    let repeat = email("repeat-move", 8);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], first.clone())],
    );
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the first delivery moved", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    peer.state().drop_move = Some(DropMove::After);
    let uid = peer.deliver(repeat.clone(), vec![]);
    peer.wait_for("the repeat moved and the service reconnected", |s| {
        s.folder(ACCEPTED).len() == 2 && s.logins == 2 && s.idling == 1
    });
    let log = server.stop();
    let (store, source) = home.store(&peer);
    let intakes = store.intakes(&source).unwrap();
    assert_eq!(intakes.len(), 1);
    assert_eq!(intakes[0].raw, Some(first));
    assert_eq!(peer.state().folder(ACCEPTED)[1].raw, repeat);
    let delivery = format!("INBOX {VALIDITY}/{uid}");
    assert!(
        log.contains(&format!(
            "{delivery}: repeat delivery for Intake {} is recorded, but MOVE outcome is uncertain:",
            intakes[0].id
        )),
        "{log}"
    );
    assert!(
        !log.contains(&format!("{delivery} stays in INBOX")),
        "{log}"
    );
}

#[test]
fn domain_literal_message_ids_distinguish_intakes_and_keep_the_original_bytes() {
    assert_message_id_deliveries("<one@[(x)]>", "<two@[(x)]>");
}

#[test]
fn utf8_atom_message_ids_distinguish_intakes_and_keep_the_original_bytes() {
    assert_message_id_deliveries("<caf\u{e9}@example.org>", "<th\u{e9}@example.org>");
}

#[test]
fn utf8_literal_message_ids_distinguish_intakes_and_keep_the_original_bytes() {
    assert_message_id_deliveries("<one@[\u{e9}]>", "<two@[\u{e9}]>");
}

fn assert_message_id_deliveries(first_id: &str, second_id: &str) {
    let raw = |id, body| {
        format!("Message-ID: {id}\r\nDate: Wed, 30 Dec 2026 12:00:00 +0000\r\nFrom: supplier@example.org\r\nSubject: Invoice\r\n\r\n{body}").into_bytes()
    };
    let first = raw(first_id, "original");
    let second = raw(second_id, "original");
    let repeat = raw(first_id, "changed");
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], first.clone()),
            message(2, vec![], second.clone()),
            message(3, vec![], repeat.clone()),
        ],
    );
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("all three deliveries in accepted", |s| {
        s.inbox().is_empty() && s.folder(ACCEPTED).len() == 3 && s.idling == 1
    });
    let log = server.stop();
    let (store, source) = home.store(&peer);
    let rows = store.intakes(&source).unwrap();
    let actual: Vec<_> = rows.iter().map(|row| row.raw.as_deref()).collect();
    assert_eq!(
        actual,
        [Some(first.as_slice()), Some(second.as_slice())],
        "second email stored: {}; third email stored: {}",
        actual.contains(&Some(second.as_slice())),
        actual.contains(&Some(repeat.as_slice()))
    );
    assert!(
        log.contains(&format!(
            "INBOX {VALIDITY}/3 repeat delivery for Intake {}",
            rows[0].id
        )),
        "{log}"
    );
}

#[test]
fn repeat_deliveries_with_and_without_message_id_only_move_to_accepted() {
    let by_id =
        b"Message-ID: <same-id@example.test>\r\nContent-Type: application/pdf\r\n\r\n%PDF-original"
            .to_vec();
    let fallback =
        format!("From: supplier@example.test\r\nSubject: no ID\r\n\r\n{SECRET}").into_bytes();
    let with_trace = |raw: &[u8]| [&b"Received: elsewhere\r\n"[..], raw].concat();
    let repeats = [with_trace(&email("same-id", 1)), with_trace(&fallback)];
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], by_id.clone()),
            message(2, vec!["\\Seen"], fallback.clone()),
            message(3, vec!["\\Flagged"], repeats[0].clone()),
            message(4, vec!["\\Seen"], repeats[1].clone()),
            message(5, vec![], fallback.clone()),
        ],
    );
    let home = Home::new(&peer, "");
    let log_path = home.path("repeat-first.log");
    let server = Running(Some(
        home.command()
            .stderr(fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
    ));
    peer.wait_for("all five deliveries in accepted", |s| {
        s.inbox().is_empty() && s.folder(ACCEPTED).len() == 5 && s.idling == 1
    });
    let failure = format!("Intake {} failed (run ", IntakeId::derive(&fallback));
    wait_for_log(&log_path, |log| {
        log.contains("extracted 1 Document(s):") && log.contains(&failure)
    });
    server.stop();
    let log = fs::read_to_string(&log_path).unwrap();
    assert_eq!(log.matches("extracted 1 Document(s):").count(), 1, "{log}");
    assert_eq!(log.matches(&failure).count(), 1, "{log}");
    let initial = {
        let (store, source) = home.store(&peer);
        store.intakes(&source).unwrap()
    };
    assert_eq!(initial.len(), 2);
    assert_eq!(initial[0].raw, None);
    assert_eq!(initial[0].state, IntakeState::Extracted);
    let id = DocumentId::derive(initial[0].id, PartPosition::new(0));
    let documents = SqliteDocumentStore::open(&home.path("state")).unwrap();
    let original = documents.get(id).unwrap().unwrap();
    assert_eq!(original.document.bytes.as_ref(), b"%PDF-original");
    drop(documents);
    assert_eq!(initial[1].raw.as_deref(), Some(fallback.as_slice()));
    for (uid, intake) in [(3, initial[0].id), (4, initial[1].id), (5, initial[1].id)] {
        let line = format!("INBOX {VALIDITY}/{uid} repeat delivery for Intake {intake}");
        println!(
            "{}",
            log.lines()
                .find(|entry| entry.contains(&line))
                .unwrap_or_else(|| panic!("{log}"))
        );
    }
    assert_eq!(log.matches("accepted: Intake ").count(), 2, "{log}");

    const NEW: u32 = 4_000_000_001;
    {
        let mut state = peer.state();
        assert_eq!(state.folder(ACCEPTED)[2].raw, repeats[0]);
        assert_eq!(state.folder(ACCEPTED)[2].flags, ["\\Flagged"]);
        assert_eq!(state.folder(ACCEPTED)[3].raw, repeats[1]);
        assert_eq!(state.folder(ACCEPTED)[3].flags, ["\\Seen"]);
        // Move two accepted messages back to a recreated INBOX, reusing their original UIDs.
        let mut returned = state
            .folders
            .get_mut(ACCEPTED)
            .unwrap()
            .drain(..2)
            .collect::<Vec<_>>();
        for (uid, email) in (1..).zip(&mut returned) {
            email.uid = uid;
        }
        state.validity = NEW;
        state.folders.insert("INBOX".to_owned(), returned);
    }
    let server = home.spawn();
    peer.wait_for("both returned emails moved again", |s| {
        s.inbox().is_empty() && s.folder(ACCEPTED).len() == 5 && s.idling == 1
    });
    let log = server.stop();
    assert!(!log.contains("extracted "), "{log}");
    assert!(!log.contains(&failure), "{log}");
    let documents = SqliteDocumentStore::open(&home.path("state")).unwrap();
    let stored = documents.get(id).unwrap().unwrap();
    assert_eq!(stored.stored_at, original.stored_at);
    assert_eq!(stored.document.bytes, original.document.bytes);
    for (uid, intake) in [(1, initial[0].id), (2, initial[1].id)] {
        assert!(
            log.contains(&format!(
                "INBOX {NEW}/{uid} repeat delivery for Intake {intake}"
            )),
            "{log}"
        );
    }
    assert!(!log.contains("accepted: Intake "), "{log}");
    {
        let state = peer.state();
        for uid in [1, 2] {
            for command in [
                format!("UID FETCH {uid} (UID BODY.PEEK[])"),
                format!("UID MOVE {uid} \"{ACCEPTED}\""),
            ] {
                assert_eq!(
                    state.commands.iter().filter(|c| **c == command).count(),
                    2,
                    "{:?}",
                    state.commands
                );
            }
        }
        assert_eq!(state.folder(ACCEPTED)[3].raw, by_id);
        assert_eq!(state.folder(ACCEPTED)[4].raw, fallback);
        assert_eq!(state.folder(ACCEPTED)[4].flags, ["\\Seen"]);
        assert!(state.folder(FAILED).is_empty());
        assert!(state.violations.is_empty(), "{:?}", state.violations);
    }
    let (store, source) = home.store(&peer);
    assert_eq!(store.intakes(&source).unwrap(), initial);
}

#[test]
fn a_refused_move_is_transient_never_a_failure() {
    let raw = email("refused-move", 5);
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![message(1, vec![], raw.clone())]);
    peer.state().refuse_moves = 1;
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("the refused MOVE", |s| s.refuse_moves == 0 && s.idling == 1);
    let log = server.stop();
    assert!(
        log.contains("is recorded, but not moved: the server refused to move the email"),
        "{log}"
    );
    {
        let state = peer.state();
        assert_eq!(state.inbox(), [message(1, vec![], raw.clone())]);
        assert!(state.folder(FAILED).is_empty());
    }
    {
        let (store, source) = home.store(&peer);
        assert_eq!(store.intakes(&source).unwrap().len(), 1);
        assert!(store.failures(&source).unwrap().is_empty());
    }
    let server = home.spawn();
    peer.wait_for("the move after restart", |s| s.folder(ACCEPTED).len() == 1);
    server.stop();
}

#[test]
fn an_untrusted_server_certificate_is_refused_before_login() {
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], email("x", 1))],
    );
    let home = Home::new(&peer, "");
    home.configure(
        &peer,
        &format!("ca_file = \"{}\"\n", fixture("other-ca.pem").display()),
    );
    let server = home.spawn();
    peer.wait_for("a refused handshake", |s| s.tls_failures >= 1);
    let log = server.stop();
    assert!(log.contains("mailbox: cannot connect: TLS failed"), "{log}");
    let state = peer.state();
    assert!(state.commands.is_empty(), "{:?}", state.commands);
    assert_eq!(state.inbox().len(), 1);
}

#[test]
fn a_trusted_certificate_for_another_name_is_refused_before_login() {
    // The chain is trusted: valid for its own name under the configured CA.
    let leaf = CertificateDer::from_pem_file(fixture("other-name.pem")).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.pem")).unwrap())
        .unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier =
        rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .unwrap();
    let verify = |name: &'static str| {
        verifier.verify_server_cert(
            &leaf,
            &[],
            &rustls::pki_types::ServerName::try_from(name).unwrap(),
            &[],
            rustls::pki_types::UnixTime::now(),
        )
    };
    verify("mail.example.test").unwrap();
    assert!(
        matches!(
            verify("127.0.0.1"),
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName
                    | rustls::CertificateError::NotValidForNameContext { .. }
            ))
        ),
        "{:?}",
        verify("127.0.0.1")
    );

    // Served for the configured host 127.0.0.1, it is refused by the running service.
    let peer = Peer::start_as(
        "other-name.pem",
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], email("x", 1))],
    );
    let home = Home::new(&peer, "");
    let server = home.spawn();
    peer.wait_for("a refused handshake", |s| s.tls_failures >= 1);
    let log = server.stop();
    assert!(log.contains("mailbox: cannot connect: TLS failed"), "{log}");
    let state = peer.state();
    assert_eq!(state.logins, 0);
    assert!(state.commands.is_empty(), "{:?}", state.commands);
    assert_eq!(state.inbox(), [message(1, vec![], email("x", 1))]);
}

#[test]
fn an_email_the_store_cannot_write_stays_in_inbox_while_other_mail_is_accepted() {
    // The store's file stays below 256 KiB; the large email cannot fit under that size.
    const FILE_LIMIT: u64 = 256 * 1024;
    let large = email("large", 512 * 1024);
    let small = email("small", 5);
    let peer = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec!["\\Seen"], large.clone()),
            message(2, vec![], small.clone()),
        ],
    );
    let home = Home::new(&peer, "max_message_bytes = 2097152\n");
    let server = home.spawn_with_file_limit(FILE_LIMIT);
    peer.wait_for("the small email", |s| {
        s.folder(ACCEPTED).len() == 1 && s.idling == 1
    });
    assert!(home.status().starts_with("status running"));
    let log = server.stop();
    // EFBIG is an I/O error; a write cut short at the limit would read as a full disk.
    let deferred = "INBOX 3857529045/1 stays in INBOX, eligible again after 60s or a restart: \
                    cannot accept the email: ";
    assert!(
        log.contains(&format!("{deferred}I/O error"))
            || log.contains(&format!("{deferred}disk full")),
        "{log}"
    );
    {
        let state = peer.state();
        assert_eq!(state.inbox(), [message(1, vec!["\\Seen"], large.clone())]);
        assert_eq!(state.folder(ACCEPTED).len(), 1);
        assert_eq!(state.folder(ACCEPTED)[0].raw, small);
        assert!(state.folder(FAILED).is_empty());
        assert!(
            state
                .commands
                .iter()
                .any(|c| c == "UID FETCH 1 (UID BODY.PEEK[])"),
            "{:?}",
            state.commands
        );
        assert!(state.violations.is_empty(), "{:?}", state.violations);
    }
    {
        let (store, source) = home.store(&peer);
        let raws: Vec<_> = store
            .intakes(&source)
            .unwrap()
            .into_iter()
            .map(|i| i.raw)
            .collect();
        assert_eq!(raws, [Some(small.clone())]);
        assert!(store.failures(&source).unwrap().is_empty());
    }

    // Without the fault, a restart accepts the large email at once.
    let server = home.spawn();
    peer.wait_for("the large email", |s| s.folder(ACCEPTED).len() == 2);
    server.stop();
    {
        let state = peer.state();
        assert!(state.inbox().is_empty());
        assert_eq!(state.folder(ACCEPTED)[1].raw, large);
        assert_eq!(state.folder(ACCEPTED)[1].flags, ["\\Seen"]);
    }
    let (store, source) = home.store(&peer);
    let raws: Vec<_> = store
        .intakes(&source)
        .unwrap()
        .into_iter()
        .map(|i| i.raw)
        .collect();
    assert_eq!(raws, [Some(small), Some(large)]);
}

#[test]
fn startup_refuses_a_shared_password_file_or_state_directory() {
    let peer = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    let home = Home::new(&peer, "");
    fs::set_permissions(home.path("password"), fs::Permissions::from_mode(0o640)).unwrap();
    let out = wait(home.spawn().0.take().unwrap());
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let log = String::from_utf8(out.stderr).unwrap();
    assert!(
        log.contains("`password_file` must be a regular file owned by the service's user"),
        "{log}"
    );
    assert!(!log.contains(PASSWORD));

    let assert_path_redacted = |log: &str, name: &str| {
        let configured = home.path(name);
        let canonical = configured.canonicalize().unwrap();
        for path in [configured, canonical] {
            assert!(!log.contains(path.to_str().unwrap()), "{log}");
        }
    };
    fs::set_permissions(home.path("password"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(home.path("state"), fs::Permissions::from_mode(0o755)).unwrap();
    let out = wait(home.spawn().0.take().unwrap());
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let log = String::from_utf8(out.stderr).unwrap();
    assert!(log.contains("it must be yours, mode 700"), "{log}");
    assert_path_redacted(&log, "state");
    assert_eq!(peer.state().logins, 0);
    fs::set_permissions(home.path("state"), fs::Permissions::from_mode(0o700)).unwrap();

    // Symlinks to private targets are refused as given, and nothing is created behind them.
    let refused = |swap: &str, target: &str, expected: &str| {
        fs::rename(home.path(swap), home.path(target)).unwrap();
        std::os::unix::fs::symlink(home.path(target), home.path(swap)).unwrap();
        let out = wait(home.spawn().0.take().unwrap());
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let log = String::from_utf8(out.stderr).unwrap();
        assert!(log.contains(expected), "{log}");
        assert!(!log.contains(PASSWORD));
        if swap == "state" {
            assert_path_redacted(&log, swap);
            assert_path_redacted(&log, target);
        }
        fs::remove_file(home.path(swap)).unwrap();
        fs::rename(home.path(target), home.path(swap)).unwrap();
    };
    refused(
        "password",
        "real-password",
        "`password_file` must be a regular file owned by the service's user",
    );
    let entries = || {
        let mut names: Vec<_> = fs::read_dir(home.path("state"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = entries();
    refused(
        "state",
        "real-state",
        "it must be yours, mode 700): permission denied",
    );
    assert_eq!(entries(), before);
    assert_eq!(peer.state().logins, 0);
}
