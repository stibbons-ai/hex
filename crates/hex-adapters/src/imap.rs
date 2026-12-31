//! The configured mailbox over IMAP with implicit TLS (port 993 by default), std threads only.
//!
//! Safety rules: messages are read with `BODY.PEEK[]`, which never sets `\Seen`, and no flag
//! is ever stored. Mail leaves INBOX only by `UID MOVE` (RFC 6851), which keeps its flags; a
//! server without `MOVE` is refused rather than falling back to copy and delete. A UID is used
//! only in the session whose `SELECT` reported its UIDVALIDITY. Every command has a total time
//! bound, every line and literal a size bound, and [`Stop`] interrupts a blocked read at once.
//! Errors carry no server text, which may quote mail or credentials.

use std::collections::HashSet;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hex_application::{ConnectionCause, InboxSession, Listed, MailError};
use hex_domain::{MailDelivery, MailSource, Placement, Uid, UidValidity};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::config::MailboxSettings;
use crate::control::euid;

/// Longest response line accepted, literals excluded.
const MAX_LINE: usize = 1024 * 1024;
/// Extra room for the lines and bookkeeping around a fetched body.
const BODY_OVERHEAD: u64 = 64 * 1024;
/// Bookkeeping charged per kept line and literal on top of its bytes, so many tiny records
/// count as the memory they take.
const RECORD: u64 = 64;
/// Most a reply other than a body fetch may hold, records included.
/// shortcut: an INBOX of more than about 100,000 emails cannot be listed; list it in UID
/// ranges once one is seen.
const MAX_REPLY: u64 = 16 * 1024 * 1024;
/// Largest password or CA file read.
const MAX_FILE: u64 = 1024 * 1024;
/// An IDLE is renewed this often (RFC 2177 asks for less than 29 minutes), which also rescans.
const IDLE_RENEWAL: Duration = Duration::from_secs(5 * 60);
/// Least average transfer rate, in bytes per second, a command must keep once its
/// `timeout_secs` are spent: each byte received extends its deadline by `1 / MIN_RATE` s.
const MIN_RATE: u64 = 16 * 1024;

/// Ends the mail worker: wakes its sleeps and shuts down its open connection.
#[derive(Default)]
pub struct Stop {
    state: Mutex<(bool, Option<TcpStream>)>,
    woken: Condvar,
}

impl Stop {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trigger(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.0 = true;
        if let Some(socket) = state.1.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        self.woken.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    /// Sleeps for `duration` unless stopped first; `false` once stopped.
    pub fn sleep(&self, duration: Duration) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (state, _) = self
            .woken
            .wait_timeout_while(state, duration, |state| !state.0)
            .unwrap_or_else(PoisonError::into_inner);
        !state.0
    }

    /// Keeps a handle on `socket` so [`Stop::trigger`] can shut it down, until the returned
    /// guard drops it with the connection.
    fn watch(&self, socket: &TcpStream) -> Result<Watched<'_>, MailError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.0 {
            return Err(MailError::Stopped);
        }
        state.1 = Some(socket.try_clone().map_err(|e| io_error("connect", &e))?);
        Ok(Watched(self))
    }

    fn check(&self) -> Result<(), MailError> {
        if self.is_stopped() {
            Err(MailError::Stopped)
        } else {
            Ok(())
        }
    }
}

/// Closes [`Stop`]'s handle on a connection's socket when the connection ends, so the server
/// sees it closed without waiting for the next connection or for Stop.
struct Watched<'a>(&'a Stop);

impl Drop for Watched<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.1 = None;
    }
}

/// A password read from a private file; never printed.
struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Why the mailbox could not be set up. Names files by setting, never by content.
#[derive(Debug)]
pub enum SetupError {
    /// The password file is not a regular file of this account without group or other access.
    PasswordFileNotPrivate,
    /// The password file is empty, too large, or not one line of printable ASCII.
    InvalidPassword,
    /// A file could not be read.
    Read(&'static str, io::ErrorKind),
    /// The CA file holds no usable PEM certificate.
    InvalidCaFile,
    /// The system offered no trusted certificate.
    NoSystemRoots,
    /// TLS could not be configured.
    Tls,
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PasswordFileNotPrivate => f.write_str(
                "`password_file` must be a regular file owned by the service's user with no \
                 group or other access (mode 600)",
            ),
            Self::InvalidPassword => f.write_str(
                "`password_file` must hold one line of printable ASCII, at most 1024 bytes",
            ),
            Self::Read(setting, kind) => write!(f, "cannot read `{setting}`: {kind}"),
            Self::InvalidCaFile => f.write_str("`ca_file` holds no valid PEM certificate"),
            Self::NoSystemRoots => f.write_str("the system has no trusted certificates"),
            Self::Tls => f.write_str("cannot configure TLS"),
        }
    }
}

impl std::error::Error for SetupError {}

fn read_limited(path: &Path, setting: &'static str) -> Result<Vec<u8>, SetupError> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FILE).read_to_end(&mut bytes))
        .map_err(|e| SetupError::Read(setting, e.kind()))?;
    Ok(bytes)
}

/// The password in `path`, a private file of the account `owner`. The opened file itself is
/// checked, so a path changed meanwhile cannot substitute another; a symlink as the last
/// component is refused, and a FIFO opens without blocking and is refused too.
fn read_password(path: &Path, owner: u32) -> Result<Secret, SetupError> {
    let read = |e: io::Error| SetupError::Read("password_file", e.kind());
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP) => SetupError::PasswordFileNotPrivate,
            _ => read(e),
        })?;
    let meta = file.metadata().map_err(read)?;
    if !meta.is_file() || meta.uid() != owner || meta.mode() & 0o077 != 0 {
        return Err(SetupError::PasswordFileNotPrivate);
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE).read_to_end(&mut bytes).map_err(read)?;
    let line = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.is_empty() || line.len() > 1024 || !line.iter().all(|b| (0x20..0x7f).contains(b)) {
        return Err(SetupError::InvalidPassword);
    }
    Ok(Secret(String::from_utf8_lossy(line).into_owned()))
}

/// The configured mailbox: opens sessions with its INBOX selected.
pub struct ImapMailbox<'a> {
    settings: &'a MailboxSettings,
    password: Secret,
    tls: Arc<ClientConfig>,
    stop: &'a Stop,
    /// [`IDLE_RENEWAL`]; only tests shorten it.
    idle_renewal: Duration,
}

impl<'a> ImapMailbox<'a> {
    /// Reads the password and trusted certificates; connects nothing yet.
    pub fn new(settings: &'a MailboxSettings, stop: &'a Stop) -> Result<Self, SetupError> {
        let password = read_password(&settings.password_file, euid())?;
        let mut roots = RootCertStore::empty();
        match &settings.ca_file {
            Some(path) => {
                let pem = read_limited(path, "ca_file")?;
                for cert in CertificateDer::pem_slice_iter(&pem) {
                    let cert = cert.map_err(|_| SetupError::InvalidCaFile)?;
                    roots.add(cert).map_err(|_| SetupError::InvalidCaFile)?;
                }
                if roots.is_empty() {
                    return Err(SetupError::InvalidCaFile);
                }
            }
            None => {
                // Unreadable system certificates are skipped, as a browser would.
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
                if roots.is_empty() {
                    return Err(SetupError::NoSystemRoots);
                }
            }
        }
        // ring keeps the build to one small C/asm crate (aws-lc-rs vendors AWS-LC). Deprecated
        // only for lacking post-quantum key exchange, which IMAP servers do not require.
        // shortcut: classical key exchange; switch to aws-lc-rs once post-quantum TLS matters.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|_| SetupError::Tls)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            settings,
            password,
            tls: Arc::new(tls),
            stop,
            idle_renewal: IDLE_RENEWAL,
        })
    }

    /// The account whose deliveries this mailbox reads.
    pub fn source(&self) -> MailSource {
        MailSource::new(&self.settings.user, &self.settings.host, self.settings.port)
    }

    /// Connects, authenticates and selects INBOX, within the time bound for each step.
    pub fn open(&self) -> Result<ImapSession<'_>, MailError> {
        let socket = self.connect()?;
        let watched = self.stop.watch(&socket)?;
        let tls = ClientConnection::new(self.tls.clone(), self.settings.server_name.clone())
            .map_err(|_| connection("connect", ConnectionCause::Tls))?;
        let mut conn = Conn {
            stream: StreamOwned::new(tls, socket),
            buf: Vec::new(),
            budget: Budget::new(Instant::now(), self.settings.timeout, 0),
            stop: self.stop,
            _watched: watched,
            broken: false,
            validity: None,
        };
        let greeting = conn.response("connect", None, None, MAX_REPLY)?;
        if greeting
            .line
            .strip_prefix(b"* ")
            .and_then(|text| keyword(text, b"OK"))
            .is_none()
        {
            return Err(connection("connect", ConnectionCause::Protocol));
        }
        let mut session = ImapSession {
            mailbox: self,
            conn,
            tag: 0,
            idle: false,
            exists: 0,
            new_mail: false,
        };
        let capabilities = session.capabilities()?;
        if capabilities.contains("LOGINDISABLED") {
            return Err(MailError::Unsupported("LOGIN over TLS"));
        }
        let login = format!(
            "LOGIN {} {}",
            quoted(&self.settings.user),
            quoted(&self.password.0)
        );
        match session.command("log in", &login, None)?.status {
            Status::Ok => {}
            Status::No => return Err(MailError::Authentication),
            Status::Bad => return Err(connection("log in", ConnectionCause::Protocol)),
        }
        // Servers may announce more after login.
        let capabilities = session.capabilities()?;
        if !capabilities.contains("MOVE") {
            return Err(MailError::Unsupported("MOVE"));
        }
        session.idle = capabilities.contains("IDLE");
        let selected = session.command("select INBOX", "SELECT INBOX", None)?;
        selected.ok("select INBOX")?;
        if selected.validity.is_none() {
            return Err(session.conn.protocol("select INBOX"));
        }
        Ok(session)
    }

    /// Tries each resolved address in turn. [`Stop`] is checked before resolving and before
    /// each address, but cannot interrupt the step under way: stopping waits for the running
    /// name resolution or for one connect attempt, at most `timeout`.
    fn connect(&self) -> Result<TcpStream, MailError> {
        self.stop.check()?;
        // shortcut: name resolution uses the system resolver's own time bound; bound it here
        // if a stalled resolver is ever seen.
        let addresses = (self.settings.host.as_str(), self.settings.port)
            .to_socket_addrs()
            .map_err(|e| io_error("resolve the server", &e))?;
        let mut last = connection("connect", ConnectionCause::Io(io::ErrorKind::NotFound));
        for address in addresses {
            self.stop.check()?;
            match TcpStream::connect_timeout(&address, self.settings.timeout) {
                Ok(socket) => {
                    socket
                        .set_write_timeout(Some(self.settings.timeout))
                        .map_err(|e| io_error("connect", &e))?;
                    return Ok(socket);
                }
                Err(e) => last = io_error("connect", &e),
            }
        }
        Err(last)
    }
}

/// An IMAP quoted string. Settings and the password file allow printable ASCII only.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Only an OK status with a well-formed leading code may contain the word UIDVALIDITY
/// or the prefix `[UIDVALIDITY`. ASCII letters, digits, `-`, `_` and `$` join words.
/// A misspelling, including UIDVALIDITY with letters attached outside a code, can go undetected.
fn uid_validity(line: &[u8], status: Option<&[u8]>) -> Result<Option<UidValidity>, ()> {
    const NAME: &[u8] = b"UIDVALIDITY";
    let parsed = (|| {
        let code = keyword(status?, b"OK")?.strip_prefix(b"[")?;
        let value = keyword(code, NAME)?;
        let end = value.iter().position(|&b| b == b']')?;
        let text = &value[end + 1..];
        if !text.is_empty() && !text.starts_with(b" ") {
            return None;
        }
        UidValidity::new(nz_number(&value[..end])?)
    })();
    let word_byte = |&b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'$');
    if parsed.is_none()
        && line.windows(NAME.len()).enumerate().any(|(start, word)| {
            let before = line[..start].last();
            word.eq_ignore_ascii_case(NAME)
                && (before == Some(&b'[')
                    || (!before.is_some_and(word_byte)
                        && !line.get(start + NAME.len()).is_some_and(word_byte)))
        })
    {
        return Err(());
    }
    Ok(parsed)
}

fn connection(during: &'static str, cause: ConnectionCause) -> MailError {
    MailError::Connection { during, cause }
}

fn io_error(during: &'static str, e: &io::Error) -> MailError {
    let cause = match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => ConnectionCause::TimedOut,
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => ConnectionCause::Closed,
        // rustls reports certificate and protocol failures as invalid data.
        io::ErrorKind::InvalidData => ConnectionCause::Tls,
        kind => ConnectionCause::Io(kind),
    };
    connection(during, cause)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    No,
    Bad,
}

/// One response line, or the announcement and payload of a body FETCH.
struct Line {
    line: Vec<u8>,
    body: Option<Body>,
    held: u64,
    tagged: Option<Status>,
    validity: Option<UidValidity>,
}

struct Body {
    uid: Option<u64>,
    bytes: Vec<u8>,
}

/// A command's untagged responses and tagged status.
struct Reply {
    untagged: Vec<Vec<u8>>,
    fetched: Vec<Fetch>,
    body: Option<Vec<u8>>,
    status: Status,
    validity: Option<UidValidity>,
}

impl Reply {
    fn ok(&self, during: &'static str) -> Result<(), MailError> {
        match self.status {
            Status::Ok => Ok(()),
            Status::No | Status::Bad => Err(MailError::Refused { during }),
        }
    }
}

/// A command's time bounds: it fails after `quiet` without a byte, or at `deadline`, which
/// starts `timeout` ahead and moves on by `1 / MIN_RATE` s per byte received, up to `cap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Budget {
    quiet: Duration,
    deadline: Instant,
    cap: Instant,
}

impl Budget {
    /// From `now`: `timeout` of silence or in total, extended for up to `bytes` received.
    fn new(now: Instant, timeout: Duration, bytes: u64) -> Self {
        let deadline = now + timeout;
        Self {
            quiet: timeout,
            deadline,
            cap: deadline + earned(bytes),
        }
    }

    fn received(&mut self, bytes: usize) {
        self.deadline = (self.deadline + earned(bytes as u64)).min(self.cap);
    }

    /// How long the next read may wait from `now`; zero once the deadline passed.
    fn wait(&self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now).min(self.quiet)
    }
}

/// The time `bytes` earn at [`MIN_RATE`].
fn earned(bytes: u64) -> Duration {
    Duration::from_secs(bytes / MIN_RATE)
        + Duration::from_micros((bytes % MIN_RATE) * 1_000_000 / MIN_RATE)
}

/// The TLS connection with a read buffer and the current command's time bounds.
struct Conn<'a> {
    stream: StreamOwned<ClientConnection, TcpStream>,
    buf: Vec<u8>,
    budget: Budget,
    stop: &'a Stop,
    _watched: Watched<'a>,
    /// The connection can no longer be used.
    broken: bool,
    /// First value announced in the session; SELECT must itself confirm it.
    validity: Option<UidValidity>,
}

impl Conn<'_> {
    fn fail(&mut self, during: &'static str, e: &io::Error) -> MailError {
        self.broken = true;
        if self.stop.is_stopped() {
            MailError::Stopped
        } else {
            io_error(during, e)
        }
    }

    fn send(&mut self, during: &'static str, bytes: &[u8]) -> Result<(), MailError> {
        let sent = self
            .stream
            .write_all(bytes)
            .and_then(|()| self.stream.flush());
        sent.map_err(|e| self.fail(during, &e))
    }

    /// Reads more plaintext within the time bounds. A probe returns false if the socket
    /// would block. TLS is driven one read at a time, even while one record trickles in.
    fn fill(&mut self, during: &'static str, probe: bool) -> Result<bool, MailError> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match self.stream.conn.reader().read(&mut chunk) {
                Ok(0) => return Err(self.closed(during)),
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    return Ok(true);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(self.fail(during, &e)),
            }
            // Handshake messages, alerts and key updates.
            while self.stream.conn.wants_write() {
                let written = self.stream.conn.write_tls(&mut self.stream.sock);
                written.map_err(|e| self.fail(during, &e))?;
            }
            let remaining = self.budget.wait(Instant::now());
            if remaining.is_zero() {
                self.broken = true;
                return Err(connection(during, ConnectionCause::TimedOut));
            }
            let mode = if probe {
                self.stream.sock.set_nonblocking(true)
            } else {
                self.stream.sock.set_read_timeout(Some(remaining))
            };
            mode.map_err(|e| self.fail(during, &e))?;
            let read = self.stream.conn.read_tls(&mut self.stream.sock);
            if probe {
                self.stream
                    .sock
                    .set_nonblocking(false)
                    .map_err(|e| self.fail(during, &e))?;
            }
            match read {
                Ok(0) => return Err(self.closed(during)),
                Err(e) if probe && e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Ok(n) => self.budget.received(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(self.fail(during, &e)),
            }
            if self.stream.conn.process_new_packets().is_err() {
                // Tell the server why, as rustls's own stream does.
                let _ = self.stream.conn.write_tls(&mut self.stream.sock);
                let e = io::Error::from(io::ErrorKind::InvalidData);
                return Err(self.fail(during, &e));
            }
        }
    }

    fn closed(&mut self, during: &'static str) -> MailError {
        self.broken = true;
        if self.stop.is_stopped() {
            MailError::Stopped
        } else {
            connection(during, ConnectionCause::Closed)
        }
    }

    /// One line without its CRLF. A bare CR or LF could hide a response, so it ends the connection.
    fn line(&mut self, during: &'static str) -> Result<Vec<u8>, MailError> {
        let mut searched = 0;
        loop {
            if let Some(end) = self.buf[searched..].windows(2).position(|w| w == b"\r\n") {
                let end = searched + end;
                if end > MAX_LINE || self.buf[..end].iter().any(|b| matches!(b, b'\r' | b'\n')) {
                    self.broken = true;
                    return Err(connection(during, ConnectionCause::Protocol));
                }
                let line = self.buf[..end].to_vec();
                self.buf.drain(..end + 2);
                return Ok(line);
            }
            if self.buf.strip_suffix(b"\r").unwrap_or(&self.buf).len() > MAX_LINE {
                self.broken = true;
                return Err(connection(during, ConnectionCause::Protocol));
            }
            searched = self.buf.len().saturating_sub(1);
            self.fill(during, false)?;
        }
    }

    /// One response, at most `room` bytes including bookkeeping. Only a body fetch may
    /// read a literal, at most the requested limit. Only its known UID can yield `TooLarge`.
    fn response(
        &mut self,
        during: &'static str,
        tag: Option<&str>,
        body: Option<(Uid, u64)>,
        room: u64,
    ) -> Result<Line, MailError> {
        let line = self.line(during)?;
        let (tagged, status) = if let Some(text) = line.strip_prefix(b"* ") {
            (None, Some(text))
        } else if line.starts_with(b"+") {
            (None, None)
        } else {
            let text = tag
                .and_then(|tag| line.strip_prefix(tag.as_bytes()))
                .and_then(|rest| rest.strip_prefix(b" "))
                .ok_or_else(|| self.protocol(during))?;
            let status = if keyword(text, b"OK").is_some() {
                Status::Ok
            } else if keyword(text, b"NO").is_some() {
                Status::No
            } else if keyword(text, b"BAD").is_some() {
                Status::Bad
            } else {
                return Err(self.protocol(during));
            };
            (Some(status), Some(text))
        };
        let validity = self.check_validity(&line, status, during)?;
        let mut held = RECORD + line.len() as u64;
        if held > room {
            return Err(self.protocol(during));
        }
        let literal = if is_untagged_data(&line) {
            literal_size(&line).map_err(|()| self.protocol(during))?
        } else {
            None
        };
        let Some((prefix, size)) = literal else {
            return Ok(Line {
                line,
                body: None,
                held,
                tagged,
                validity,
            });
        };
        // A misplaced literal could swallow a UIDVALIDITY notice; a wrong size on the requested BODY[] is undetectable.
        let (uid, limit) = body.ok_or_else(|| self.protocol(during))?;
        let before = body_prefix(prefix).ok_or_else(|| self.protocol(during))?;
        held = held.saturating_add(RECORD + size);
        if size > limit || held > room {
            return Err(
                if size > limit && before.uid == Some(u64::from(uid.get())) {
                    self.broken = true;
                    MailError::TooLarge { size }
                } else {
                    self.protocol(during)
                },
            );
        }
        let size = usize::try_from(size).expect("bounded by limit");
        self.buf.reserve(size.saturating_sub(self.buf.len()));
        while self.buf.len() < size {
            self.fill(during, false)?;
        }
        let rest = self.buf.split_off(size);
        let mut bytes = std::mem::replace(&mut self.buf, rest);
        bytes.shrink_to_fit();
        let suffix = self.line(during)?;
        self.check_validity(&suffix, None, during)?;
        held = held.saturating_add(suffix.len() as u64);
        if held > room {
            return Err(self.protocol(during));
        }
        let after = if suffix == b")" {
            Fetch::default()
        } else {
            let items = suffix
                .strip_prefix(b" ")
                .and_then(|s| s.strip_suffix(b")"))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| self.protocol(during))?;
            Fetch::parse(items, true).ok_or_else(|| self.protocol(during))?
        };
        if !before.agrees_with(&after) {
            return Err(self.protocol(during));
        }
        Ok(Line {
            line,
            body: Some(Body {
                uid: before.uid.or(after.uid),
                bytes,
            }),
            held,
            tagged,
            validity,
        })
    }

    fn check_validity(
        &mut self,
        line: &[u8],
        status: Option<&[u8]>,
        during: &'static str,
    ) -> Result<Option<UidValidity>, MailError> {
        let validity = uid_validity(line, status).map_err(|()| self.protocol(during))?;
        if let Some(value) = validity
            && *self.validity.get_or_insert(value) != value
        {
            return Err(self.protocol(during));
        }
        Ok(validity)
    }

    fn protocol(&mut self, during: &'static str) -> MailError {
        self.broken = true;
        connection(during, ConnectionCause::Protocol)
    }
}

/// Status and other non-data lines treat a trailing `{n}` as text (RFC 3501 §9).
fn is_untagged_data(line: &[u8]) -> bool {
    let Some(rest) = line.strip_prefix(b"*") else {
        return false;
    };
    let start = rest.iter().position(|b| !matches!(b, b' ' | b'\t'));
    let word = &rest[start.unwrap_or(rest.len())..];
    let end = word.iter().position(|b| !b.is_ascii_alphanumeric());
    let word = &word[..end.unwrap_or(word.len())];
    !word.is_empty()
        && ![&b"OK"[..], b"NO", b"BAD", b"BYE", b"PREAUTH"]
            .iter()
            .any(|status| word.eq_ignore_ascii_case(status))
}

/// The prefix and size of a trailing `{n}`; rejects `{n+}`, `{n-}` and sizes beyond number64.
fn literal_size(line: &[u8]) -> Result<Option<(&[u8], u64)>, ()> {
    let Some(open) = line.strip_suffix(b"}") else {
        return Ok(None);
    };
    let Some(start) = open.iter().rposition(|&b| b == b'{') else {
        return Ok(None);
    };
    let (digits, nonsync) = match &open[start + 1..] {
        [digits @ .., b'+' | b'-'] => (digits, true),
        digits => (digits, false),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return Ok(None);
    }
    if nonsync {
        return Err(());
    }
    let size = std::str::from_utf8(digits).map_err(drop)?;
    size.parse::<i64>()
        .map(|size| Some((&line[..start], size.unsigned_abs())))
        .map_err(drop)
}

/// A session with INBOX selected under `validity`.
pub struct ImapSession<'a> {
    mailbox: &'a ImapMailbox<'a>,
    conn: Conn<'a>,
    tag: u32,
    idle: bool,
    /// INBOX's message count as last announced, less expunges since.
    exists: u32,
    /// INBOX grew since the last scan began.
    new_mail: bool,
}

impl ImapSession<'_> {
    /// Sends `command` and collects the reply, all within the time bounds.
    fn command(
        &mut self,
        during: &'static str,
        command: &str,
        body: Option<(Uid, u64)>,
    ) -> Result<Reply, MailError> {
        let tag = self.begin(during, command)?;
        self.finish(during, &tag, body)
    }

    /// Sends `command` under a fresh tag, which it returns, and starts its time bounds.
    fn begin(&mut self, during: &'static str, command: &str) -> Result<String, MailError> {
        if self.conn.broken {
            return Err(connection(during, ConnectionCause::Closed));
        }
        let settings = self.mailbox.settings;
        // Handle UIDVALIDITY behind the last reply; bytes still in flight cannot be seen.
        self.conn.budget = Budget::new(Instant::now(), settings.timeout, 0);
        while !self.conn.buf.is_empty() || self.conn.fill(during, true)? {
            let response = self.conn.response(during, None, None, MAX_REPLY)?;
            self.notice(&response.line, during)?;
        }
        self.tag += 1;
        let tag = format!("h{}", self.tag);
        self.conn.budget = Budget::new(Instant::now(), settings.timeout, settings.max_bytes);
        self.conn
            .send(during, format!("{tag} {command}\r\n").as_bytes())?;
        Ok(tag)
    }

    /// Notes an untagged line and returns any parsed FETCH metadata.
    fn notice(&mut self, line: &[u8], during: &'static str) -> Result<Option<Fetch>, MailError> {
        if line.starts_with(b"* BYE") {
            return Err(self.conn.closed(during));
        }
        if let Some(count) = untagged_count(line, b"EXISTS") {
            self.new_mail |= count > self.exists;
            self.exists = count;
        } else if untagged_count(line, b"EXPUNGE").is_some() {
            self.exists = self.exists.saturating_sub(1);
        }
        if let Some(fetch) = fetch_items(line, false).and_then(|items| Fetch::parse(items, false)) {
            Ok(Some(fetch))
        } else if is_fetch_response(line) {
            Err(self.conn.protocol(during))
        } else {
            Ok(None)
        }
    }

    /// Keeps the untagged lines or the requested body until tagged completion.
    /// Each response must fit in the remaining room, including ones we do not keep.
    fn finish(
        &mut self,
        during: &'static str,
        tag: &str,
        body: Option<(Uid, u64)>,
    ) -> Result<Reply, MailError> {
        let mut reply = Reply {
            untagged: Vec::new(),
            fetched: Vec::new(),
            body: None,
            status: Status::Ok,
            validity: None,
        };
        let mut room = match body {
            Some((_, limit)) => limit.saturating_add(BODY_OVERHEAD),
            None => MAX_REPLY,
        };
        loop {
            let response = match self.conn.response(during, Some(tag), body, room) {
                // A larger body contradicts the one already received; it cannot justify a refusal.
                Err(MailError::TooLarge { .. }) if reply.body.is_some() => {
                    return Err(self.conn.protocol(during));
                }
                result => result?,
            };
            reply.validity = response.validity.or(reply.validity);
            if let Some(status) = response.tagged {
                reply.status = status;
                return Ok(reply);
            }
            // The literal's announcement and continuation were already checked together.
            let metadata = if response.body.is_some() {
                None
            } else {
                self.notice(&response.line, during)?
            };
            if let Some((uid, _)) = body {
                if let Some(found) = response.body
                    && found.uid == Some(u64::from(uid.get()))
                {
                    if let Some(previous) = &reply.body {
                        if *previous != found.bytes {
                            return Err(self.conn.protocol(during));
                        }
                    } else {
                        room -= response.held;
                        reply.body = Some(found.bytes);
                    }
                }
            } else {
                room -= response.held;
                if let Some(fetch) = metadata {
                    reply.fetched.push(fetch);
                } else {
                    reply.untagged.push(response.line);
                }
            }
        }
    }

    fn capabilities(&mut self) -> Result<HashSet<String>, MailError> {
        let reply = self.command("read capabilities", "CAPABILITY", None)?;
        reply.ok("read capabilities")?;
        Ok(reply
            .untagged
            .iter()
            .filter_map(|line| line.strip_prefix(b"* CAPABILITY "))
            .flat_map(|caps| caps.split(|&b| b == b' '))
            .map(|cap| String::from_utf8_lossy(cap).to_ascii_uppercase())
            .collect())
    }

    fn poll(&self) -> Result<(), MailError> {
        if self.mailbox.stop.sleep(self.mailbox.settings.poll) {
            Ok(())
        } else {
            Err(MailError::Stopped)
        }
    }

    fn selected(&self, delivery: MailDelivery, during: &'static str) -> Result<(), MailError> {
        if self.conn.validity == Some(delivery.validity) {
            Ok(())
        } else {
            Err(MailError::Refused { during })
        }
    }
}

/// Recognize FETCH even with malformed separators or a missing item list.
fn is_fetch_response(line: &[u8]) -> bool {
    let mut words = line.split(|&b| matches!(b, b' ' | b'\t'));
    if words.next() != Some(b"*") {
        return false;
    }
    let mut words = words.filter(|word| !word.is_empty());
    words
        .next()
        .is_some_and(|word| word.iter().all(u8::is_ascii_digit))
        && words
            .next()
            .and_then(|word| word.split(|b: &u8| !b.is_ascii_alphanumeric()).next())
            .is_some_and(|word| word.eq_ignore_ascii_case(b"FETCH"))
}

/// The `FETCH (…)` item list of `* <n> FETCH (…)`.
fn fetch_items(line: &[u8], strict: bool) -> Option<&[u8]> {
    let rest = line.strip_prefix(b"* ")?;
    let space = rest.iter().position(|&b| b == b' ')?;
    let sequence = &rest[..space];
    if strict {
        nz_number(sequence)?;
    } else if sequence.is_empty() || !sequence.iter().all(u8::is_ascii_digit) {
        return None;
    }
    keyword(&rest[space + 1..], b"FETCH")?.strip_prefix(b"(")
}

fn body_prefix(prefix: &[u8]) -> Option<Fetch> {
    let items = fetch_items(prefix.strip_suffix(b" ")?, true)?;
    let mut parts = items.rsplitn(2, |&b| b == b' ');
    parts
        .next()?
        .eq_ignore_ascii_case(b"BODY[]")
        .then_some(())?;
    match parts.next() {
        Some([]) => None,
        Some(items) => Fetch::parse(items, true),
        None => Some(Fetch::default()),
    }
}

/// What follows `keyword` at the start of `line`, matched case-insensitively (RFC 3501 §9)
/// and ending the line or followed by a space, which is skipped.
fn keyword<'a>(line: &'a [u8], keyword: &[u8]) -> Option<&'a [u8]> {
    if !line.get(..keyword.len())?.eq_ignore_ascii_case(keyword) {
        return None;
    }
    match &line[keyword.len()..] {
        [] => Some(&[]),
        [b' ', rest @ ..] => Some(rest),
        _ => None,
    }
}

/// `n` of `* <n> <kind>`, such as `* 3 EXISTS`.
fn untagged_count(line: &[u8], kind: &[u8]) -> Option<u32> {
    let rest = line.strip_prefix(b"* ")?;
    let (count, rest) = rest.split_at(rest.iter().position(|&b| b == b' ')?);
    if !rest[1..].eq_ignore_ascii_case(kind) || !count.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(count).ok()?.parse().ok()
}

#[derive(Default)]
struct Fetch {
    uid: Option<u64>,
    size: Option<u64>,
}

impl Fetch {
    /// Literal framing requires strict RFC 3501 spacing and only known items.
    /// Without literals, read through unneeded values to check all the metadata.
    fn parse(mut items: &[u8], strict: bool) -> Option<Self> {
        let mut uid = None;
        let mut size = None;
        loop {
            if strict {
                if items.is_empty() {
                    break;
                }
            } else {
                items = trim_spaces(items);
                if let Some(tail) = items.strip_prefix(b")") {
                    if !trim_spaces(tail).is_empty() {
                        return None;
                    }
                    break;
                }
            }
            let name = fetch_token(&mut items, strict)?;
            items = items.strip_prefix(b" ")?;
            if !strict {
                items = trim_spaces(items);
            }
            let start = items;
            let value = match items {
                [b'(', rest @ ..] => {
                    items = after_fetch_list(rest, strict)?;
                    &start[..start.len() - items.len()]
                }
                [b'"', rest @ ..] if !strict => {
                    items = after_fetch_quote(rest)?;
                    &start[..start.len() - items.len()]
                }
                [b'"', ..] => return None,
                _ => fetch_token(&mut items, strict)?,
            };
            let is_uid = name.eq_ignore_ascii_case(b"UID");
            if is_uid || name.eq_ignore_ascii_case(b"RFC822.SIZE") {
                let slot = if is_uid { &mut uid } else { &mut size };
                let number = if strict {
                    Some(u64::from(if is_uid {
                        nz_number(value)?
                    } else {
                        decimal_u32(value)?
                    }))
                } else {
                    std::str::from_utf8(value)
                        .ok()
                        .filter(|value| value.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|value| value.parse().ok())
                };
                if *slot.get_or_insert(number) != number {
                    return None;
                }
            } else if strict && !(name.eq_ignore_ascii_case(b"FLAGS") && valid_flags(value)) {
                return None;
            }
            if strict && items.is_empty() {
                break;
            }
            if strict || !items.starts_with(b")") {
                items = items.strip_prefix(b" ")?;
                if items.is_empty() {
                    return None;
                }
            }
        }
        Some(Self {
            uid: uid.flatten(),
            size: size.flatten(),
        })
    }

    fn agrees_with(&self, other: &Self) -> bool {
        self.uid.zip(other.uid).is_none_or(|(a, b)| a == b)
            && self.size.zip(other.size).is_none_or(|(a, b)| a == b)
    }
}

fn trim_spaces(items: &[u8]) -> &[u8] {
    &items[items.iter().take_while(|&&b| b == b' ').count()..]
}

/// Scan from just after an opening quote; an escape consumes the next byte.
fn after_fetch_quote(mut bytes: &[u8]) -> Option<&[u8]> {
    while let Some((&byte, rest)) = bytes.split_first() {
        bytes = match byte {
            b'"' => return Some(rest),
            b'\\' => rest.get(1..)?,
            _ => rest,
        };
    }
    None
}

/// Scan from just after the opening parenthesis. Brackets in values are ordinary bytes.
fn after_fetch_list(mut bytes: &[u8], strict: bool) -> Option<&[u8]> {
    let mut depth = 1;
    while let Some((&byte, rest)) = bytes.split_first() {
        bytes = match byte {
            b'(' => {
                depth += 1;
                rest
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(rest);
                }
                rest
            }
            b'"' if strict => return None,
            b'"' => after_fetch_quote(rest)?,
            _ => rest,
        };
    }
    None
}

fn fetch_token<'a>(items: &mut &'a [u8], strict: bool) -> Option<&'a [u8]> {
    let mut depth = 0usize;
    let mut bytes = *items;
    while let Some((&byte, rest)) = bytes.split_first() {
        bytes = match byte {
            b'[' if !strict => {
                depth += 1;
                rest
            }
            b']' if !strict => {
                depth = depth.checked_sub(1)?;
                rest
            }
            b'(' if depth != 0 => after_fetch_list(rest, strict)?,
            b'"' if depth != 0 => after_fetch_quote(rest)?,
            b'"' | b'\t' if !strict && depth == 0 => return None,
            b' ' | b')' | b'(' if depth == 0 => break,
            _ => rest,
        };
    }
    let token = &items[..items.len() - bytes.len()];
    *items = bytes;
    (depth == 0 && !token.is_empty()).then_some(token)
}

fn decimal_u32(bytes: &[u8]) -> Option<u32> {
    bytes.iter().all(u8::is_ascii_digit).then_some(())?;
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn nz_number(bytes: &[u8]) -> Option<u32> {
    (!bytes.starts_with(b"0")).then_some(())?;
    decimal_u32(bytes)
}

fn valid_flags(value: &[u8]) -> bool {
    let Some(flags) = value.strip_prefix(b"(").and_then(|s| s.strip_suffix(b")")) else {
        return false;
    };
    flags.is_empty()
        || flags.split(|&b| b == b' ').all(|flag| {
            let atom = flag.strip_prefix(b"\\").unwrap_or(flag);
            !atom.is_empty()
                && atom
                    .iter()
                    .all(|b| (0x21..=0x7e).contains(b) && !b"(){%*\"\\]".contains(b))
        })
}

impl InboxSession for ImapSession<'_> {
    fn list(&mut self) -> Result<Vec<Listed>, MailError> {
        let during = "list INBOX";
        let validity = self.conn.validity.expect("selected on open");
        // This scan covers any mail announced so far.
        self.new_mail = false;
        let search = self.command(during, "UID SEARCH ALL", None)?;
        search.ok(during)?;
        // `UID FETCH 1:*` on an empty INBOX is an error on some servers.
        let empty = !search
            .untagged
            .iter()
            .filter_map(|line| keyword(line.strip_prefix(b"* ")?, b"SEARCH"))
            .any(|rest| !rest.is_empty());
        if empty {
            return Ok(Vec::new());
        }
        let sizes = self.command(during, "UID FETCH 1:* (UID RFC822.SIZE)", None)?;
        let mut listed = Vec::new();
        for fetch in &sizes.fetched {
            let uid = fetch
                .uid
                .and_then(|uid| u32::try_from(uid).ok())
                .and_then(Uid::new);
            if let (Some(uid), Some(size)) = (uid, fetch.size) {
                listed.push(Listed {
                    delivery: MailDelivery { validity, uid },
                    size,
                });
            }
        }
        listed.sort_by_key(|listed| listed.delivery.uid);
        if listed.windows(2).any(|pair| {
            pair[0].delivery.uid == pair[1].delivery.uid && pair[0].size != pair[1].size
        }) {
            return Err(self.conn.protocol(during));
        }
        sizes.ok(during)?;
        listed.dedup_by_key(|listed| listed.delivery.uid);
        Ok(listed)
    }

    fn fetch(&mut self, delivery: MailDelivery, limit: u64) -> Result<Vec<u8>, MailError> {
        let during = "fetch the email";
        self.selected(delivery, during)?;
        let command = format!("UID FETCH {} (UID BODY.PEEK[])", delivery.uid);
        let reply = self.command(during, &command, Some((delivery.uid, limit)))?;
        reply.ok(during)?;
        // Expunged meanwhile, or the server answered without the body.
        reply.body.ok_or(MailError::Refused { during })
    }

    fn move_to(&mut self, delivery: MailDelivery, placement: Placement) -> Result<(), MailError> {
        let during = "move the email";
        self.selected(delivery, during)?;
        let folder = match placement {
            Placement::Accepted => &self.mailbox.settings.accepted,
            Placement::Failed => &self.mailbox.settings.failed,
        };
        let command = format!("UID MOVE {} {}", delivery.uid, quoted(folder));
        self.command(during, &command, None)?.ok(during)
    }

    fn wait(&mut self) -> Result<(), MailError> {
        // Announced during the last scan: rescan at once.
        if self.new_mail {
            return Ok(());
        }
        if !self.idle {
            return self.poll();
        }
        let during = "wait for new mail";
        let tag = self.begin(during, "IDLE")?;
        let mut started = false;
        let renewal = self.mailbox.idle_renewal;
        self.conn.budget = Budget::new(Instant::now(), renewal, 0);
        loop {
            let response = match self.conn.response(during, Some(&tag), None, MAX_REPLY) {
                Ok(response) => response,
                // Renewal is due: end this IDLE and rescan.
                Err(MailError::Connection {
                    cause: ConnectionCause::TimedOut,
                    ..
                }) if started => break,
                Err(e) => return Err(e),
            };
            if response.tagged.is_some() {
                // The server ended or refused the IDLE; poll rather than rescan at once.
                return self.poll();
            }
            self.notice(&response.line, during)?;
            if response.line.starts_with(b"+") {
                started = true;
                // Mail announced before the continuation ends the IDLE at once.
                if self.new_mail {
                    break;
                }
                self.conn.budget = Budget::new(Instant::now(), renewal, 0);
            } else if started && self.new_mail {
                break;
            }
        }
        // A renewal timeout leaves any partial line buffered, outside a literal; the stream
        // itself is intact.
        self.conn.broken = false;
        self.conn.budget = Budget::new(Instant::now(), self.mailbox.settings.timeout, 0);
        self.conn.send(during, b"DONE\r\n")?;
        self.finish(during, &tag, None)?.ok(during)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hex_application::InboxSession;
    use std::fs;

    #[test]
    fn size_fetch_items_are_read_by_name_without_literal_framing_rules() {
        let line = b"* 03 FETCH (FLAGS (\\Seen $a[) X[TEXT] token  UID 017 RFC822.SIZE 42)  ";
        let fetch = Fetch::parse(fetch_items(line, false).unwrap(), false).unwrap();
        assert_eq!(fetch.uid, Some(17));
        assert_eq!(fetch.size, Some(42));
        assert!(fetch_items(b"* OK [UIDVALIDITY 3] ok", false).is_none());
    }

    #[test]
    fn numeric_fetch_items_must_agree() {
        for strict in [true, false] {
            for items in [
                &b"UID 7 UID 8"[..],
                b"UID 8 UID 7",
                b"RFC822.SIZE 22 RFC822.SIZE 23",
            ] {
                let terminated = [items, b")"].concat();
                let input = if strict { items } else { &terminated };
                assert!(Fetch::parse(input, strict).is_none(), "{input:?}");
            }
        }
        for items in [
            &b"UID 7 UID x)"[..],
            b"UID x UID 7)",
            b"RFC822.SIZE x RFC822.SIZE 22)",
        ] {
            assert!(Fetch::parse(items, false).is_none(), "{items:?}");
        }
        assert_eq!(Fetch::parse(b"UID x)", false).unwrap().uid, None);
    }

    #[test]
    fn quoted_fetch_values_and_header_lists_do_not_hide_later_items() {
        let mut failures = Vec::new();
        for value in [
            r#"X "escaped \" quote""#,
            r#"X "escaped backslash\\""#,
            r#"X (("))"))"#,
            r#"X ("(")"#,
            r#"BODY[HEADER.FIELDS ("X]Y")] NIL"#,
            "BODY[HEADER.FIELDS (X[)] NIL",
            "BODY[HEADER.FIELDS (X])] NIL",
            r#"BODY[HEADER.FIELDS (X[ "Y]Z)" W])] NIL"#,
        ] {
            let items = format!("{value} UID 7 RFC822.SIZE 22)");
            let actual = Fetch::parse(items.as_bytes(), false).map(|fetch| (fetch.uid, fetch.size));
            if actual != Some((Some(7), Some(22))) {
                failures.push(format!(
                    "{items}: expected UID 7 and size 22, got {actual:?}"
                ));
            }
            let items = format!("UID 7 {value} UID 8)");
            if Fetch::parse(items.as_bytes(), false).is_some() {
                failures.push(format!("{items}: accepted conflicting UIDs"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn equal_repeated_metadata_in_a_size_listing_is_listed() {
        let (port, _) = peer(|tag, command| match command {
            "UID SEARCH ALL" => format!("* SEARCH 4\r\n{tag} OK\r\n"),
            "UID FETCH 1:* (UID RFC822.SIZE)" => {
                format!(
                    "* 1 FETCH (UID 4 RFC822.SIZE 22 UID 4 RFC822.SIZE 22)\r\n\
                     * 1 FETCH (UID 4 RFC822.SIZE 22)\r\n{tag} OK\r\n"
                )
            }
            _ => session(tag, command),
        });
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(port, dir.path());
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut session = mailbox.open().unwrap();
        let listed = session.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].delivery, body_delivery());
        assert_eq!(listed[0].size, 22);
    }

    #[test]
    fn valid_mail_is_listed_past_invalid_size_and_uid_entries() {
        let (port, received) = peer(|tag, command| match command {
            "UID SEARCH ALL" => format!("* SEARCH 1 2 3 4 5 6 7 8 9\r\n{tag} OK\r\n"),
            "UID FETCH 1:* (UID RFC822.SIZE)" => format!(
                "* 1 FETCH (UID 1)\r\n\
                 * 2 FETCH (UID 2 RFC822.SIZE -1)\r\n\
                 * 3 FETCH (UID 3 RFC822.SIZE 18446744073709551616)\r\n\
                 * 4 FETCH (UID 4 RFC822.SIZE 22)\r\n\
                 * 5 FETCH (RFC822.SIZE 25)\r\n\
                 * 6 FETCH (UID 0 RFC822.SIZE 26)\r\n\
                 * 7 FETCH (UID 4294967296 RFC822.SIZE 27)\r\n\
                 * 8 FETCH (UID +8 RFC822.SIZE 28)\r\n\
                 * 9 FETCH (UID 9 RFC822.SIZE +29)\r\n{tag} OK\r\n"
            ),
            _ => session(tag, command),
        });
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(port, dir.path());
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut session = mailbox.open().unwrap();
        for _ in 0..2 {
            let listed = session.list().unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].delivery, body_delivery());
            assert_eq!(listed[0].size, 22);
        }
        let received = received.lock().unwrap();
        assert_eq!(received.iter().filter(|l| l.contains(" LOGIN ")).count(), 1);
    }

    #[test]
    fn conflicting_listing_metadata_is_a_protocol_error_even_on_refusal() {
        for listing in [
            "* 1 FETCH (UID 4 RFC822.SIZE 22 RFC822.SIZE 23)\r\n",
            "* 1 FETCH (UID 4 RFC822.SIZE 22)\r\n* 1 FETCH (UID 4 RFC822.SIZE 23)\r\n",
        ] {
            let (port, _) = peer(move |tag, command| match command {
                "UID SEARCH ALL" => format!("* SEARCH 4\r\n{tag} OK\r\n"),
                "UID FETCH 1:* (UID RFC822.SIZE)" => format!("{listing}{tag} NO\r\n"),
                _ => session(tag, command),
            });
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(port, dir.path());
            let stop = Stop::new();
            let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
            let mut session = mailbox.open().unwrap();
            assert!(
                matches!(
                    session.list(),
                    Err(MailError::Connection {
                        during: "list INBOX",
                        cause: ConnectionCause::Protocol,
                    })
                ),
                "{listing:?}"
            );
        }
    }

    #[test]
    fn fetch_metadata_across_segments_must_agree() {
        let parse = |items| Fetch::parse(items, true).unwrap();
        let before = parse(b"UID 7 RFC822.SIZE 22");
        assert!(before.agrees_with(&parse(b"UID 7 RFC822.SIZE 22")));
        assert!(before.agrees_with(&parse(b"FLAGS ()")));
        assert!(!before.agrees_with(&parse(b"UID 8 RFC822.SIZE 22")));
        assert!(!before.agrees_with(&parse(b"UID 7 RFC822.SIZE 23")));
    }

    #[test]
    fn literal_markers_have_a_bounded_decimal_size() {
        assert_eq!(
            literal_size(b"* 1 FETCH (BODY[] {123}"),
            Ok(Some((b"* 1 FETCH (BODY[] ".as_slice(), 123)))
        );
        assert_eq!(literal_size(b"* OK done"), Ok(None));
        assert_eq!(literal_size(b"* OK {foo}"), Ok(None));
        // IMAP's number64 ends at i64::MAX; a larger size is no literal hex can read.
        assert_eq!(
            literal_size(b"* 1 FETCH (BODY[] {9223372036854775807}"),
            Ok(Some((b"* 1 FETCH (BODY[] ".as_slice(), i64::MAX as u64)))
        );
        for line in [
            &b"* 1 FETCH (BODY[] {9223372036854775808}"[..],
            b"* 1 FETCH (BODY[] {18446744073709551616}",
            b"* LIST () \"/\" {5+}",
            b"* LIST () \"/\" {5-}",
            b"* LIST () \"/\" {18446744073709551616+}",
        ] {
            assert_eq!(literal_size(line), Err(()), "{line:?}");
        }
    }

    #[test]
    fn status_and_non_data_lines_treat_literal_markers_as_text() {
        for line in [
            &b"* OK progress {1}"[..],
            b"* NO progress {1}",
            b"* BAD progress {1}",
            b"* BYE progress {1}",
            b"* PREAUTH progress {1}",
            b"* ok progress {1}",
            b"* PreAuth progress {1}",
            b"*OK progress {1}",
            b"* \t OK\tprogress {1}",
            b"* OK[X] {1}",
            b"* [X] {1}",
            b"* {1}",
            b"*",
            b"h1 OK done {1}",
            b"h1 FETCH {1}",
            b"+ idling {1}",
            b"",
        ] {
            assert!(
                !is_untagged_data(line),
                "{:?}",
                String::from_utf8_lossy(line)
            );
        }
        for line in [
            &b"* 1 FETCH (BODY[] {1}"[..],
            b"* LIST () \"/\" {1}",
            b"* \t list () \"/\" {1}",
            b"* OKAY {1}",
        ] {
            assert!(
                is_untagged_data(line),
                "{:?}",
                String::from_utf8_lossy(line)
            );
        }
    }

    #[test]
    fn only_the_announced_body_of_the_fetched_uid_is_too_large() {
        let announced_uid = |line: &[u8]| {
            let (prefix, _) = literal_size(line).unwrap().unwrap();
            body_prefix(prefix).and_then(|fetch| fetch.uid)
        };
        assert_eq!(announced_uid(b"* 1 FETCH (UID 7 BODY[] {9999}"), Some(7));
        assert_eq!(
            announced_uid(b"* 1 FETCH (uid 7 FLAGS (\\Seen) body[] {9999}"),
            Some(7)
        );
        // Another UID, no UID yet, another item or no FETCH: nothing is known of UID 7.
        for line in [
            &b"* 2 FETCH (UID 8 BODY[] {9999}"[..],
            b"* 1 FETCH (BODY[] {9999}",
            b"* 1 FETCH (UID 7 BODY[HEADER] {9999}",
            b"* 1 FETCH (UID 7 X ({9999}",
            b"* OK [ALERT] {9999}",
        ] {
            assert_ne!(announced_uid(line), Some(7), "{line:?}");
        }
    }

    #[test]
    fn untagged_counts_are_read_by_kind() {
        assert_eq!(untagged_count(b"* 4 EXISTS", b"EXISTS"), Some(4));
        assert_eq!(untagged_count(b"* 4 exists", b"EXISTS"), Some(4));
        assert_eq!(untagged_count(b"* 4 EXPUNGE", b"EXISTS"), None);
        assert_eq!(untagged_count(b"* OK EXISTS", b"EXISTS"), None);
        assert_eq!(untagged_count(b"* 4 FETCH (UID 1)", b"EXISTS"), None);
    }

    #[test]
    fn a_command_may_run_long_while_bytes_arrive_but_not_past_its_cap() {
        let start = Instant::now();
        let second = Duration::from_secs(1);
        let mut budget = Budget::new(start, second, 4 * MIN_RATE);
        assert_eq!(budget.wait(start), second);
        // Silence ends a command after `timeout`, however much it may still earn.
        assert_eq!(budget.wait(start + second), Duration::ZERO);
        // Each MIN_RATE bytes earn a second: the deadline moves to 4 s, but each read may
        // still be silent for 1 s at most.
        budget.received(MIN_RATE as usize * 3);
        assert_eq!(budget.wait(start + 2 * second), second);
        assert_eq!(budget.wait(start + 3 * second + second / 2), second / 2);
        assert_eq!(budget.wait(start + 4 * second), Duration::ZERO);
        // The cap: 1 s plus 4 s earned at most, however much arrives.
        budget.received(MIN_RATE as usize * 10);
        assert_eq!(budget.deadline, start + 5 * second);
        assert_eq!(budget.wait(start + 5 * second), Duration::ZERO);
        assert_eq!(earned(MIN_RATE / 2), second / 2);
    }

    #[test]
    fn stopping_wakes_a_long_sleep_at_once() {
        let stop = Arc::new(Stop::new());
        let sleeper = stop.clone();
        let (done, slept) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(sleeper.sleep(Duration::from_secs(3600))));
        stop.trigger();
        assert_eq!(slept.recv_timeout(Duration::from_secs(5)), Ok(false));
    }

    /// Lines a [`peer`] received, in order; `DONE` included.
    type Received = Arc<Mutex<Vec<String>>>;

    /// A one-connection IMAP server over TLS on loopback. It greets, then sends what `answer`
    /// returns for each `(tag, command)`; `DONE` comes with the tag of the IDLE it ends.
    fn peer(answer: impl FnMut(&str, &str) -> String + Send + 'static) -> (u16, Received) {
        let (port, received, _) = peer_with_write_hook(answer, |_, _| {});
        (port, received)
    }

    fn peer_with_write_hook(
        mut answer: impl FnMut(&str, &str) -> String + Send + 'static,
        mut written: impl FnMut(&str, &mut StreamOwned<rustls::ServerConnection, TcpStream>)
        + Send
        + 'static,
    ) -> (u16, Received, std::thread::JoinHandle<()>) {
        use rustls::pki_types::PrivateKeyDer;
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../hex-server/tests/fixtures/tls");
        let certs = CertificateDer::pem_file_iter(fixtures.join("server.pem"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_file(fixtures.join("server.key")).unwrap();
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Received::default();
        let log = received.clone();
        let thread = std::thread::spawn(move || {
            let socket = listener.accept().unwrap().0;
            socket.set_nodelay(true).unwrap();
            let conn = rustls::ServerConnection::new(Arc::new(tls)).unwrap();
            let mut stream = StreamOwned::new(conn, socket);
            let (mut buf, mut tag) = (Vec::new(), String::new());
            let mut chunk = [0u8; 4096];
            let _ = stream.write_all(b"* OK ready\r\n");
            loop {
                while let Some(end) = buf.windows(2).position(|w| w == b"\r\n") {
                    let line = String::from_utf8(buf.drain(..end + 2).collect()).unwrap();
                    let line = line.trim_end();
                    log.lock().unwrap().push(line.to_owned());
                    let command = match line.split_once(' ') {
                        Some((t, command)) => {
                            tag = t.to_owned();
                            command
                        }
                        None => line,
                    };
                    if stream.write_all(answer(&tag, command).as_bytes()).is_ok() {
                        written(command, &mut stream);
                    }
                }
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => {
                        log.lock().unwrap().push(CLOSED.to_owned());
                        return;
                    }
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
        });
        (port, received, thread)
    }

    /// Logged by a [`peer`] once the client closed the connection.
    const CLOSED: &str = "<closed>";

    /// Waits up to 5 s for the [`peer`] to see the connection closed.
    fn closed(received: &Received) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if received.lock().unwrap().iter().any(|l| l == CLOSED) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// What a server with MOVE and IDLE and an empty INBOX answers to logging in and listing.
    fn session(tag: &str, command: &str) -> String {
        match command {
            "CAPABILITY" => format!("* CAPABILITY IMAP4rev1 MOVE IDLE\r\n{tag} OK\r\n"),
            "SELECT INBOX" => format!("* 0 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n{tag} OK\r\n"),
            "UID SEARCH ALL" => format!("* SEARCH\r\n{tag} OK\r\n"),
            _ => format!("{tag} OK\r\n"),
        }
    }

    /// Settings for a [`peer`] on `port`, with `dir` holding the password file.
    fn settings(port: u16, dir: &Path) -> MailboxSettings {
        use std::os::unix::fs::PermissionsExt;
        let password_file = dir.join("password");
        fs::write(&password_file, "secret\n").unwrap();
        fs::set_permissions(&password_file, fs::Permissions::from_mode(0o600)).unwrap();
        let ca =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../hex-server/tests/fixtures/tls/ca.pem");
        MailboxSettings {
            host: "127.0.0.1".to_owned(),
            server_name: rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap(),
            port,
            user: "hex@example.test".to_owned(),
            password_file,
            ca_file: Some(ca),
            category: hex_domain::Category::Er,
            accepted: "hex/accepted".to_owned(),
            failed: "hex/failed".to_owned(),
            max_bytes: 1024 * 1024,
            timeout: Duration::from_secs(5),
            poll: Duration::from_secs(3600),
        }
    }

    #[test]
    fn a_stale_delivery_is_refused_before_any_uid_command() {
        let (port, received) = peer(session);
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(port, dir.path());
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut inbox = mailbox.open().unwrap();
        let delivery = MailDelivery {
            validity: UidValidity::new(2).unwrap(),
            uid: Uid::new(4).unwrap(),
        };

        let fetch = inbox.fetch(delivery, settings.max_bytes);
        let moved = inbox.move_to(delivery, Placement::Accepted);
        drop(inbox);
        assert!(closed(&received), "peer did not see the connection close");
        assert!(
            matches!(
                fetch,
                Err(MailError::Refused {
                    during: "fetch the email"
                })
            ),
            "{fetch:?}"
        );
        assert!(
            matches!(
                moved,
                Err(MailError::Refused {
                    during: "move the email"
                })
            ),
            "{moved:?}"
        );
        let received = received.lock().unwrap();
        assert!(
            !received.iter().any(|line| line.contains(" UID ")),
            "{received:?}"
        );
    }

    #[test]
    fn only_a_private_regular_file_of_this_account_holds_the_password() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("password");
        fs::write(&file, "secret\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let refused = |path: &Path, owner| {
            matches!(
                read_password(path, owner),
                Err(SetupError::PasswordFileNotPrivate)
            )
        };
        assert_eq!(read_password(&file, euid()).unwrap().0, "secret");
        assert!(refused(&file, euid().wrapping_add(1)));
        let private_dir = dir.path().join("dir");
        fs::create_dir(&private_dir).unwrap();
        fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(refused(&private_dir, euid()));
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(refused(&link, euid()));
        // A FIFO no one writes to is refused at once, not waited on.
        let fifo = dir.path().join("fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(refused(&fifo, euid()));
        // Readable by the group, or by others.
        for mode in [0o640, 0o604] {
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            assert!(refused(&file, euid()), "{mode:o}");
        }
        assert!(matches!(
            read_password(&dir.path().join("missing"), euid()),
            Err(SetupError::Read("password_file", io::ErrorKind::NotFound))
        ));
    }

    fn responses_behind_completion(tail: String, expected: Option<ConnectionCause>) {
        use std::os::fd::AsRawFd;

        let (listed, send_tail) = std::sync::mpsc::channel();
        let (sent, written) = std::sync::mpsc::channel();
        let timeout = Duration::from_secs(5);
        let (port, received, thread) = peer_with_write_hook(
            |tag, command| match command {
                "SELECT INBOX" => format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n{tag} OK\r\n"),
                _ => session(tag, command),
            },
            move |command, stream| {
                if command == "UID SEARCH ALL" {
                    stream.flush().unwrap();
                    send_tail
                        .recv_timeout(timeout)
                        .expect("list did not finish");
                    stream.conn.writer().write_all(tail.as_bytes()).unwrap();
                    let mut wire = Vec::new();
                    while stream.conn.wants_write() {
                        stream.conn.write_tls(&mut wire).unwrap();
                    }
                    stream.sock.write_all(&wire).unwrap();
                    sent.send(wire.len()).unwrap();
                }
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings(port, dir.path());
        settings.timeout = Duration::from_secs(1);
        settings.poll = Duration::ZERO;
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut session = mailbox.open().unwrap();
        session.list().unwrap();
        listed.send(()).unwrap();
        let wire_len = written
            .recv_timeout(timeout)
            .expect("peer did not send tail");
        let socket = &session.conn.stream.sock;
        let mut peek = vec![0u8; wire_len];
        let deadline = Instant::now() + timeout;
        // A peer flush only queues bytes for sending; wait for the full tail at the client.
        loop {
            assert!(
                Instant::now() < deadline,
                "client did not receive the full tail"
            );
            // SAFETY: socket owns the fd and peek is writable for its full length.
            let n = unsafe {
                libc::recv(
                    socket.as_raw_fd(),
                    peek.as_mut_ptr().cast(),
                    peek.len(),
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if n == wire_len as isize {
                break;
            }
            if n < 0 {
                let error = io::Error::last_os_error();
                assert!(
                    matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ),
                    "peeking for peer tail: {error}"
                );
            } else {
                assert!(n > 0, "peer closed before sending the full tail");
            }
            std::thread::yield_now();
        }
        let result = session
            .command("probe", "NOOP", None)
            .and_then(|reply| reply.ok("probe"));
        if result.is_ok() && expected.is_none() {
            session.wait().unwrap();
        }
        drop(session);
        thread.join().unwrap();
        let received = received.lock().unwrap();
        assert_eq!(
            received.iter().any(|line| line.ends_with(" NOOP")),
            expected.is_none(),
            "{result:?}"
        );
        assert!(!received.iter().any(|line| line.ends_with(" IDLE")));
        if let Some(cause) = expected {
            assert!(
                matches!(result, Err(MailError::Connection { during: "probe", cause: actual }) if actual == cause),
                "{result:?}"
            );
        } else {
            result.unwrap();
        }
    }

    #[test]
    fn uidvalidity_behind_completion_is_read_from_the_socket_before_sending() {
        let mut tail = "* OK harmless progress\r\n".repeat(1024);
        tail.push_str("* OK [UIDVALIDITY 2] recreated\r\n");
        responses_behind_completion(tail, Some(ConnectionCause::Protocol));
    }

    #[test]
    fn a_stray_tag_behind_completion_ends_the_session_before_sending() {
        responses_behind_completion(
            "h6 NO stray\r\n".to_owned(),
            Some(ConnectionCause::Protocol),
        );
    }

    #[test]
    fn conflicting_uids_behind_completion_end_the_session_before_sending() {
        responses_behind_completion(
            "* 1 FETCH (UID 1 UID 2)\r\n".to_owned(),
            Some(ConnectionCause::Protocol),
        );
    }

    #[test]
    fn unreadable_fetches_behind_completion_end_the_session_before_sending() {
        for line in [
            "* 1 FETCH (UID 1) ignored",
            "* 1 FeTcH(UID 1)",
            "*  1 FETCH (UID 1)",
            "* 1\tFETCH (UID 1)",
            "* 1 FETCH (UID 1 X \"open UID 2)",
            "* 1 FETCH (UID 1 X (open UID 2",
            "* 1 FETCH (UID 1 X[open UID 2)",
            "* 1 FETCH (UID 1 BODY[HEADER.FIELDS (X[] NIL)",
            "* 1 FETCH (UID 1 X] NIL)",
            "* 1 FETCH (UID 1 X bogus\tUID\t2)",
            "* 1 FETCH (UID 1 X a\"b)",
        ] {
            responses_behind_completion(format!("{line}\r\n"), Some(ConnectionCause::Protocol));
        }
    }

    #[test]
    fn conflicting_sizes_behind_completion_end_the_session_before_sending() {
        responses_behind_completion(
            "* 1 FETCH (RFC822.SIZE 5 RFC822.SIZE 6)\r\n".to_owned(),
            Some(ConnectionCause::Protocol),
        );
    }

    #[test]
    fn harmless_responses_behind_completion_keep_the_session_and_announce_mail() {
        let mut tail = "* OK harmless progress\r\n".repeat(1024);
        // EXISTS only grows the known count if EXPUNGE was handled.
        tail.push_str(
            "* 1 EXPUNGE\r\n* 1 EXISTS\r\n+ stray {5-}\r\n\
             * OK progress {5+}\r\n* OK progress {5-}\r\n* OK progress {18446744073709551616+}\r\n\
             * 99 FETCH (UID 999 X NIL FLAGS ($a[) BODY[] \"\" MODSEQ (12) EXT ((\"((]\")))\r\n\
             * 1 FETCH (UID 1 INTERNALDATE \"17-Jul-1996 02:44:25 -0700\")\r\n\
             * 2 FETCH (UID 9 BODY[HEADER.FIELDS (X[)] NIL)\r\n\
             * 2 FETCH (UID 9 BODY[HEADER.FIELDS (X])] NIL)\r\n\
             * 2 FETCH (UID 9 BODY[HEADER.FIELDS (X[ \"Y]Z)\" W])] NIL)\r\n\
             * 1 FETCH (UID x)\r\n\
             * 1 FETCHX (UID 1 UID 2)\r\n",
        );
        responses_behind_completion(tail, None);
    }

    #[test]
    fn an_incomplete_response_behind_completion_times_out_before_sending() {
        responses_behind_completion(
            "* OK never finished".to_owned(),
            Some(ConnectionCause::TimedOut),
        );
    }

    #[test]
    fn a_bye_behind_completion_closes_the_session_before_sending() {
        responses_behind_completion(
            "* BYE closing\r\n".to_owned(),
            Some(ConnectionCause::Closed),
        );
    }

    #[test]
    fn search_and_fetch_replies_are_read_in_any_letter_case() {
        let (port, received) = peer(|tag, command| match command {
            "UID SEARCH ALL" => format!("* search 4\r\n{tag} OK\r\n"),
            "UID FETCH 1:* (UID RFC822.SIZE)" => {
                format!("* 1 Fetch (uid 4 rfc822.size 5)\r\n{tag} OK\r\n")
            }
            "UID FETCH 4 (UID BODY.PEEK[])" => {
                format!("* 1 fetch (Uid 4 body[] {{5}}\r\nhello)\r\n{tag} OK\r\n")
            }
            _ => session(tag, command),
        });
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(port, dir.path());
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut session = mailbox.open().unwrap();
        let listed = session.list().unwrap();
        let delivery = MailDelivery {
            validity: UidValidity::new(1).unwrap(),
            uid: Uid::new(4).unwrap(),
        };
        assert_eq!(listed, [Listed { delivery, size: 5 }]);
        assert_eq!(session.fetch(delivery, 1024).unwrap(), b"hello");
        session.move_to(delivery, Placement::Accepted).unwrap();
        assert!(
            received
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.ends_with(" UID MOVE 4 \"hex/accepted\"")),
        );
        // Keywords keep their boundaries.
        assert_eq!(keyword(b"SEARCH", b"SEARCH"), Some(&b""[..]));
        assert_eq!(keyword(b"search 1 2", b"SEARCH"), Some(&b"1 2"[..]));
        assert_eq!(keyword(b"SEARCHES 1", b"SEARCH"), None);
        assert!(fetch_items(b"* 1 FETCHX (UID 1)", false).is_none());
        assert!(fetch_items(b"* 1 fetch (UID 1)", false).is_some());
    }

    #[test]
    fn once_stopped_no_connection_is_attempted() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(listener.local_addr().unwrap().port(), dir.path());
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        stop.trigger();
        assert!(matches!(mailbox.open(), Err(MailError::Stopped)));
        let accepted = listener.accept().unwrap_err();
        assert_eq!(accepted.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn an_ended_session_closes_its_connection_without_stop_or_reconnect() {
        // Failed during setup, here for lack of MOVE, and dropped after use.
        let without_move = |tag: &str, command: &str| match command {
            "CAPABILITY" => format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK\r\n"),
            _ => session(tag, command),
        };
        let (port, received) = peer(without_move);
        let dir = tempfile::tempdir().unwrap();
        let stop = Stop::new();
        let first = settings(port, dir.path());
        let mailbox = ImapMailbox::new(&first, &stop).unwrap();
        assert!(matches!(
            mailbox.open(),
            Err(MailError::Unsupported("MOVE"))
        ));
        assert!(closed(&received), "{:?}", received.lock().unwrap());

        let (port, received) = peer(session);
        let second = settings(port, dir.path());
        let mailbox = ImapMailbox::new(&second, &stop).unwrap();
        let mut used = mailbox.open().unwrap();
        used.list().unwrap();
        assert!(!received.lock().unwrap().iter().any(|l| l == CLOSED));
        drop(used);
        assert!(closed(&received), "{:?}", received.lock().unwrap());
        assert!(!stop.is_stopped());
    }

    #[test]
    fn response_line_limit_includes_a_split_terminator() {
        for (len, split, accepted) in [
            (MAX_LINE + 1, false, false),
            (MAX_LINE, false, true),
            (MAX_LINE, true, true),
        ] {
            let (port, _) = peer(|tag, command| match tag {
                "h99" => "\n".to_owned(),
                _ => session(tag, command),
            });
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(port, dir.path());
            let stop = Stop::new();
            let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
            let mut session = mailbox.open().unwrap();
            if split {
                session
                    .conn
                    .send("test", b"h99 UID SEARCH ALL\r\n")
                    .unwrap();
            }
            session.conn.buf.resize(len, b'x');
            session.conn.buf.push(b'\r');
            if !split {
                session.conn.buf.push(b'\n');
            }
            let result = session.conn.line("test");
            if accepted {
                assert_eq!(result.unwrap().len(), len);
                session.list().unwrap();
            } else {
                assert!(matches!(
                    result,
                    Err(MailError::Connection {
                        cause: ConnectionCause::Protocol,
                        ..
                    })
                ));
                assert!(session.list().is_err());
            }
        }
    }

    #[test]
    fn invalid_response_starts_in_command_replies_end_the_session() {
        let failures: Vec<_> = [
            "",
            " * SEARCH",
            "**",
            "*",
            "*\tSEARCH",
            "\0* SEARCH",
            "\u{feff}* SEARCH",
            "h5OK done",
            "h5 OKAY done",
        ]
        .into_iter()
        .filter_map(|line| rejected_response("UID SEARCH ALL", &format!("{line}\r\nh5 OK\r\n")))
        .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_tag_sharing_the_current_prefix_ends_the_session() {
        for command in ["CAPABILITY", "IDLE"] {
            let (port, _) = peer(move |tag, request| {
                if request == command {
                    assert_eq!(tag, "h1");
                    "+ ready\r\nh10 OK wrong tag\r\nh1 OK\r\n".to_owned()
                } else {
                    session(tag, request)
                }
            });
            let dir = tempfile::tempdir().unwrap();
            let mut settings = settings(port, dir.path());
            settings.poll = Duration::ZERO;
            let stop = Stop::new();
            let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
            let result = mailbox.open().and_then(|mut session| {
                session.tag = 0;
                session.wait()
            });
            assert!(
                matches!(
                    result,
                    Err(MailError::Connection {
                        cause: ConnectionCause::Protocol,
                        ..
                    })
                ),
                "{command}: {result:?}"
            );
        }
    }

    #[test]
    fn only_a_matching_well_formed_uidvalidity_may_complete_a_command() {
        for (command, code, accepted) in [
            (
                "UID SEARCH ALL",
                "ok [UidValidity 1] UIDVALIDITY stays the same",
                true,
            ),
            ("UID SEARCH ALL", "OK [UIDVALIDITY 2] changed", false),
            ("UID SEARCH ALL", "OK [UIDVALIDITY 01] malformed", false),
            ("IDLE", "OK [UIDVALIDITY 1] unchanged", true),
            ("IDLE", "OK [UIDVALIDITY 2] changed", false),
            ("DONE", "OK [UIDVALIDITY 1] unchanged {5+}", true),
            ("DONE", "OK [UIDVALIDITY 2] changed", false),
        ] {
            let (port, _) = peer(move |tag, request| {
                if request == command {
                    format!("{tag} {code}\r\n")
                } else if request == "IDLE" {
                    "* 1 EXISTS\r\n+ ready\r\n".to_owned()
                } else {
                    session(tag, request)
                }
            });
            let dir = tempfile::tempdir().unwrap();
            let mut settings = settings(port, dir.path());
            settings.poll = Duration::ZERO;
            let stop = Stop::new();
            let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
            let mut session = mailbox.open().unwrap();
            let result = if command == "UID SEARCH ALL" {
                session.list().map(drop)
            } else {
                session.wait()
            };
            if accepted {
                result.unwrap();
            } else {
                assert!(
                    matches!(
                        result,
                        Err(MailError::Connection {
                            cause: ConnectionCause::Protocol,
                            ..
                        })
                    ),
                    "{command} {code}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn select_must_state_a_value_matching_every_announcement() {
        for (earlier, untagged, tagged, accepted) in [
            ("", "", "OK [UIDVALIDITY 1] selected", true),
            ("", "* OK [UIDVALIDITY 1]\r\n", "OK [UIDVALIDITY 2]", false),
            ("* OK [UIDVALIDITY 2]\r\n", "", "OK [UIDVALIDITY 1]", false),
            ("* OK [UIDVALIDITY 1]\r\n", "", "OK selected", false),
            ("* OK [UIDVALIDITY 1]\r\n", "", "OK [UIDVALIDITY 1]", true),
        ] {
            let (port, _) = peer(move |tag, command| match command {
                "CAPABILITY" => format!("{earlier}{}", session(tag, command)),
                "SELECT INBOX" => format!("{untagged}{tag} {tagged}\r\n"),
                "UID FETCH 4 (UID BODY.PEEK[])" => {
                    format!("* 1 FETCH (UID 4 BODY[] {{1}}\r\nx)\r\n{tag} OK\r\n")
                }
                _ => session(tag, command),
            });
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(port, dir.path());
            let stop = Stop::new();
            let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
            let result = mailbox.open();
            if accepted {
                assert_eq!(result.unwrap().fetch(body_delivery(), 1024).unwrap(), b"x");
            } else {
                assert!(
                    matches!(
                        result,
                        Err(MailError::Connection {
                            during: "select INBOX",
                            cause: ConnectionCause::Protocol,
                        })
                    ),
                    "{earlier:?} {untagged:?} {tagged:?}"
                );
            }
        }
    }

    #[test]
    fn uidvalidity_outside_a_status_code_ends_the_session() {
        let mut failures = Vec::new();
        for line in [
            "+ [UIDVALIDITY 1] ready",
            "* STATUS INBOX (UIDVALIDITY 1)",
            "* OK text mentions UIDVALIDITY",
            "* 1 FETCH (FLAGS (uidvalidity))",
        ] {
            failures.extend(rejected_response(
                "UID SEARCH ALL",
                &format!("{line}\r\nh5 OK\r\n"),
            ));
        }
        for response in [
            "* 1 FETCH (UID 4 FLAGS (UIDVALIDITY) BODY[] {1}\r\nx)\r\nh5 OK\r\n",
            "* 1 FETCH (UID 4 BODY[] {1}\r\nx FLAGS (UIDVALIDITY))\r\nh5 OK\r\n",
            "* 1 FETCH (UID 4 FLAGS (UIDVALIDITY) BODY[] {1025}\r\n",
        ] {
            failures.extend(rejected_response("UID FETCH 4 (UID BODY.PEEK[])", response));
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn nonsync_literals_on_data_lines_end_the_session_before_reading_them() {
        let failures: Vec<_> = ["5+", "5-", "18446744073709551616+"]
            .into_iter()
            .filter_map(|size| {
                rejected_response(
                    "UID SEARCH ALL",
                    &format!("* LIST () \"/\" {{{size}}}\r\nh5 OK\r\n"),
                )
            })
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    fn rejected_response(command: &'static str, response: &str) -> Option<String> {
        let wire = if command == "IDLE" {
            format!("+ idling\r\n{response}")
        } else {
            response.to_owned()
        };
        let (port, received, peer) = peer_with_write_hook(
            move |tag, request| {
                if request == command {
                    wire.clone()
                } else {
                    session(tag, request)
                }
            },
            |_, _| {},
        );
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings(port, dir.path());
        settings.timeout = Duration::from_millis(300);
        let stop = Stop::new();
        let mut mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        mailbox.idle_renewal = settings.timeout;
        let result = mailbox.open().and_then(|mut session| {
            let result = match command {
                "UID SEARCH ALL" => session.list().map(drop),
                "UID FETCH 4 (UID BODY.PEEK[])" => session.fetch(body_delivery(), 1024).map(drop),
                "IDLE" => session.wait(),
                _ => panic!("unexpected command: {command}"),
            };
            let _ = session.list();
            result
        });
        peer.join().unwrap();
        let received = received.lock().unwrap();
        let sent = received
            .iter()
            .position(|line| {
                line.split_once(' ')
                    .is_some_and(|(_, rest)| rest == command)
            })
            .unwrap();
        if matches!(
            result,
            Err(MailError::Connection {
                cause: ConnectionCause::Protocol,
                ..
            })
        ) && received[sent + 1..] == [CLOSED]
        {
            None
        } else {
            Some(format!(
                "{command}: {response:?}: {result:?}; next: {:?}",
                &received[sent + 1..]
            ))
        }
    }

    fn body_delivery() -> MailDelivery {
        MailDelivery {
            validity: UidValidity::new(1).unwrap(),
            uid: Uid::new(4).unwrap(),
        }
    }

    #[test]
    fn malformed_literal_responses_end_the_session_at_the_announcement() {
        let mut failures = Vec::new();
        for (command, rows) in [
            (
                "UID SEARCH ALL",
                [
                    "* 1 EXISTS {1}",
                    "* 1 RECENT {1}",
                    "* 1 EXPUNGE {1}",
                    "* SEARCH 1 {1}",
                    "* CAPABILITY X {1}",
                    "* FLAGS () {1}",
                    "* XFOO {1}",
                    "* LIST (invalid) \"/\" {1}",
                    "* LIST () \"/\" {1}",
                    "* LIST () \"ab\" {1}",
                    "* LIST () \"/\" foo {1}",
                    "* 1 FETCH (BODY[BOGUS] {1}",
                    "* 1 FETCH (UID 1 BODY[] {1}",
                ]
                .as_slice(),
            ),
            ("SELECT INBOX", ["* 1 FETCH (BODY[] {1}"].as_slice()),
            ("IDLE", ["* 1 FETCH (BODY[] {1}"].as_slice()),
            (
                "UID FETCH 4 (UID BODY.PEEK[])",
                [
                    "* 0 FETCH (BODY[] {1}",
                    "* 01 FETCH (BODY[] {1}",
                    "* 4294967296 FETCH (BODY[] {1}",
                    "* 1 FETCH (BODY[BOGUS] {1}",
                    "* 1 FETCH (BODY[TEXT] {1}",
                    "* 1 FETCH (BODY[ {1}",
                    "* 1 FETCH (BODY] {1}",
                    "* 1 FETCH (BODY[[]] {1}",
                    "* 1 FETCH (BODY[]] {1}",
                    "* 1 FETCH (BODY[]<0> {1}",
                    "* 1 FETCH (UID 0 BODY[] {1}",
                    "* 1 FETCH (UID 01 BODY[] {1}",
                    "* 1 FETCH (UID x BODY[] {1}",
                    "* 1 FETCH (UID \"4\" BODY[] {1}",
                    "* 1 FETCH (RFC822.SIZE +1 BODY[] {1}",
                    "* 1 FETCH (RFC822.SIZE 4294967296 BODY[] {1}",
                    "* 1 FETCH (FLAGS (a(b)) BODY[] {1}",
                    "* 1 FETCH (FLAGS (\"a\") BODY[] {1}",
                    "* 1 FETCH (FLAGS (a\x7f) BODY[] {1}",
                    "* 1 FETCH (FLAGS (\\) BODY[] {1}",
                    "* 1 FETCH (FLAGS (a  b) BODY[] {1}",
                    "* 1 FETCH (FLAGS a BODY[] {1}",
                    "* 1 FETCH (X 1 BODY[] {1}",
                    "* 1 FETCH (UID 4 X {foo} BODY[] {1}",
                    "* 1 FETCH (UID 4 BODY[] {5} BODY[TEXT] {1}",
                    "* 1 FETCH (UID 1BODY[] {1}",
                    "* 1 FETCH ( BODY[] {1}",
                    "* 1 FETCH (FLAGS() BODY[] {1}",
                    "* 1 FETCH (FLAGS ()UID 4 BODY[] {1}",
                    "* 1 FETCH (FLAGS ()BODY[] {1}",
                    "* 1 FETCH (BODY[]{1}",
                    "* 1 FETCH (UID 1  BODY[] {1}",
                    "* 1 FETCH (UID  4 BODY[] {1}",
                    "* 1 FETCH (UID 4  FLAGS () BODY[] {1}",
                    "* 1 FETCH (FLAGS () {1}",
                    "* 1 FETCH (UID {1}",
                    "* 1 FETCH (X {1}",
                    "* 1 FETCH (X ({1}",
                    "* 1 FETCH (FLAGS ({1}",
                    "* 1 FETCH ({1}",
                    "* 1 FETCH (UID 1) {1}",
                    "* LIST () \"/\" {1}",
                ]
                .as_slice(),
            ),
        ] {
            for row in rows {
                // No payload or completion: trying to read the literal times out.
                failures.extend(rejected_response(command, &format!("{row}\r\n")));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_literal_behind_completion_ends_the_session_before_sending() {
        responses_behind_completion(
            "* 1 FETCH (BODY[] {1}\r\n".to_owned(),
            Some(ConnectionCause::Protocol),
        );
    }

    #[test]
    fn malformed_literal_responses_end_the_session_after_the_literal() {
        let failures: Vec<_> = [
            "",
            "UID 1)",
            " )",
            ") extra",
            " X 1)",
            " UID)",
            " BODY[] {1}",
        ]
        .into_iter()
        .filter_map(|rest| {
            rejected_response(
                "UID FETCH 4 (UID BODY.PEEK[])",
                &format!("* 1 FETCH (UID 4 BODY[] {{1}}\r\nx{rest}\r\n"),
            )
        })
        .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn valid_literal_responses_keep_the_session() {
        let status_text = "* OK [UIDVALIDITY 2] x\r\n";
        let mut rows = [
            ("* 1 FETCH (UID 4 BODY[]", "hello", ")"),
            ("* 1 FETCH (UID 4 UID 4 BODY[]", "hello", " UID 4)"),
            (
                "* 1 FETCH (FLAGS (\\Seen $Label) UID 4 RFC822.SIZE 5 BODY[]",
                "hello",
                ")",
            ),
            ("* 1 FETCH (BODY[]", "hello", " UID 4 FLAGS ())"),
            ("* 1 fetch (uid 4 body[]", status_text, ")"),
        ]
        .into_iter();
        let (port, _) = peer(move |tag, command| match command {
            "UID FETCH 4 (UID BODY.PEEK[])" => {
                let (prefix, body, suffix) = rows.next().unwrap();
                format!(
                    "{prefix} {{{}}}\r\n{body}{suffix}\r\n{tag} OK\r\n",
                    body.len()
                )
            }
            _ => session(tag, command),
        });
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(port, dir.path());
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut session = mailbox.open().unwrap();
        for body in ["hello", "hello", "hello", "hello", status_text] {
            assert_eq!(
                session.fetch(body_delivery(), 1024).unwrap(),
                body.as_bytes()
            );
            assert!(session.list().unwrap().is_empty());
        }
    }

    #[test]
    fn a_second_body_of_the_requested_uid_must_match_the_first() {
        for (size, second, equal) in [(5, "first", true), (5, "other", false), (1025, "", false)] {
            let (port, _) = peer(move |tag, command| match command {
                "UID FETCH 4 (UID BODY.PEEK[])" => format!(
                    "* 1 FETCH (UID 4 BODY[] {{5}}\r\nfirst)\r\n\
                     * 1 FETCH (UID 4 BODY[] {{{size}}}\r\n{second})\r\n{tag} OK\r\n"
                ),
                _ => session(tag, command),
            });
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(port, dir.path());
            let stop = Stop::new();
            let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
            let mut session = mailbox.open().unwrap();
            let result = session.fetch(body_delivery(), 1024);
            if equal {
                assert_eq!(result.unwrap(), b"first");
            } else {
                assert!(
                    matches!(
                        result,
                        Err(MailError::Connection {
                            cause: ConnectionCause::Protocol,
                            ..
                        })
                    ),
                    "{size} {second:?}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn a_kept_literal_holds_only_its_own_bytes() {
        // The small body shares a read buffer with many following responses.
        let flood = "* OK still here\r\n".repeat(2000);
        let (port, _) = peer(move |tag, command| match command {
            "UID FETCH 4 (UID BODY.PEEK[])" => {
                format!("* 1 FETCH (UID 4 BODY[] {{1}}\r\na)\r\n{flood}{tag} OK\r\n")
            }
            _ => session(tag, command),
        });
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(port, dir.path());
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut session = mailbox.open().unwrap();
        let body = session.fetch(body_delivery(), 1024).unwrap();
        assert_eq!(body, b"a");
        assert!(body.capacity() as u64 <= RECORD, "{}", body.capacity());
    }

    #[test]
    fn a_body_literal_leaves_the_next_response_intact() {
        let (port, received) = peer(|tag, command| match command {
            "UID FETCH 4 (UID BODY.PEEK[])" => {
                format!("* 1 FETCH (UID 4 BODY[] {{1}}\r\na)\r\n* 1 EXISTS\r\n{tag} OK\r\n")
            }
            _ => session(tag, command),
        });
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings(port, dir.path());
        settings.poll = Duration::ZERO;
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut session = mailbox.open().unwrap();
        assert_eq!(session.fetch(body_delivery(), 1024).unwrap(), b"a");
        session.wait().unwrap();
        session.list().unwrap();
        // EXISTS after the literal causes an immediate rescan without IDLE.
        assert!(
            !received
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.ends_with(" IDLE"))
        );
    }

    #[test]
    fn an_unreadable_fetch_during_idle_ends_the_session() {
        let (port, _) = peer(|tag, command| match command {
            "IDLE" => format!("+ idling\r\n* 1 FETCH (UID 1 X \"open UID 2)\r\n{tag} OK\r\n"),
            _ => session(tag, command),
        });
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings(port, dir.path());
        settings.poll = Duration::ZERO;
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut session = mailbox.open().unwrap();
        assert!(matches!(
            session.wait(),
            Err(MailError::Connection {
                during: "wait for new mail",
                cause: ConnectionCause::Protocol,
            })
        ));
        assert!(matches!(
            session.list(),
            Err(MailError::Connection {
                cause: ConnectionCause::Closed,
                ..
            })
        ));
    }

    #[test]
    fn a_quoted_empty_body_is_refused_without_ending_the_session() {
        let (port, _) = peer(|tag, command| match command {
            "UID FETCH 4 (UID BODY.PEEK[])" => {
                format!("* 1 FETCH (UID 4 BODY[] \"\")\r\n{tag} OK\r\n")
            }
            _ => session(tag, command),
        });
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(port, dir.path());
        let stop = Stop::new();
        let mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        let mut session = mailbox.open().unwrap();
        assert!(matches!(
            session.fetch(body_delivery(), 1024),
            Err(MailError::Refused {
                during: "fetch the email"
            })
        ));
        assert!(session.list().unwrap().is_empty());
    }

    #[test]
    fn a_due_idle_renewal_ends_the_idle_and_rescans_in_the_same_session() {
        let (port, received) = peer(|tag, command| match command {
            "UID FETCH 4 (UID BODY.PEEK[])" => {
                format!("* 1 FETCH (UID 4 BODY[] {{1}}\r\na)\r\n{tag} OK\r\n")
            }
            "IDLE" => "+ idling\r\n".to_owned(),
            "DONE" => format!("{tag} OK idle done\r\n"),
            _ => session(tag, command),
        });
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(port, dir.path());
        let stop = Stop::new();
        let mut mailbox = ImapMailbox::new(&settings, &stop).unwrap();
        mailbox.idle_renewal = Duration::from_millis(300);
        let mut session = mailbox.open().unwrap();
        assert_eq!(session.fetch(body_delivery(), 1024).unwrap(), b"a");
        session.list().unwrap();
        let started = Instant::now();
        session.wait().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(300));
        session.list().unwrap();
        let received = received.lock().unwrap();
        let idle = received.iter().position(|l| l.ends_with(" IDLE")).unwrap();
        assert_eq!(received[idle + 1], "DONE");
        assert!(
            received[idle + 2].ends_with(" UID SEARCH ALL"),
            "{received:?}"
        );
        assert_eq!(received.iter().filter(|l| l.contains(" LOGIN ")).count(), 1);
    }

    #[test]
    fn quoted_strings_escape_quotes_and_backslashes() {
        assert_eq!(quoted(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[test]
    fn uidvalidity_distinguishes_invalid_codes_from_other_responses() {
        let cases: &[(&[u8], _)] = &[
            (
                b"* ok [UidValidity 3857529045] UIDs valid",
                Ok(Some(3_857_529_045)),
            ),
            (b"* OK [UIDVALIDITY 1]", Ok(Some(1))),
            (b"* OK [UIDVALIDITY 4294967295]", Ok(Some(u32::MAX))),
            (b"* OK [UIDVALIDITY]", Err(())),
            (b"* OK [UIDVALIDITY ]", Err(())),
            (b"* OK [UIDVALIDITY 0]", Err(())),
            (b"* OK [UIDVALIDITY 05]", Err(())),
            (b"* OK [UIDVALIDITY 4294967296]", Err(())),
            (b"* OK [UIDVALIDITY +5]", Err(())),
            (b"* OK [UIDVALIDITY -5]", Err(())),
            (b"* OK [UIDVALIDITY 5 ]", Err(())),
            (b"* OK [UIDVALIDITY  5]", Err(())),
            (b"* OK  [UIDVALIDITY 5]", Err(())),
            (b"* OK\t[UIDVALIDITY 5]", Err(())),
            (b"* OK [UIDVALIDITY\t5]", Err(())),
            (b"* OK [UIDVALIDITY bogus]", Err(())),
            (b"* OK [UIDVALIDITY \xff]", Err(())),
            (b"* OK [UIDVALIDITY", Err(())),
            (b"* OK [UIDVALIDITY 5", Err(())),
            (b"* OK [UIDVALIDITY 5]text", Err(())),
            (b"* NO [UIDVALIDITY 5]", Err(())),
            (b"* BAD [UIDVALIDITY 5]", Err(())),
            (b"* BYE [UIDVALIDITY 5]", Err(())),
            (b"* PREAUTH [UIDVALIDITY 5]", Err(())),
            (b"* OTHER [UIDVALIDITY 5]", Err(())),
            (b"* OK [UIDVALIDITYX 1]", Err(())),
            (b"* OK [UIDVALIDITY-OTHER 1]", Err(())),
            (b"* OK [UIDVALIDITY\" 5]", Err(())),
            (b"* OK [UIDVALIDITY\\ 5]", Err(())),
            (b"*  OK [UIDVALIDITY 5]", Err(())),
            (b"* [UIDVALIDITY 5]", Err(())),
            (b"* OK[UIDVALIDITY 5]", Err(())),
            (b"* OK [UIDNEXT 4]", Ok(None)),
            (b"* OK see [UIDVALIDITY 5]", Err(())),
            (b"* 1 EXISTS", Ok(None)),
            (
                b"* 1 FETCH (FLAGS (OldUidValidityBackup UIDVALIDITY))",
                Err(()),
            ),
            (b"* OK UIDVALIDITY=2", Err(())),
            (b"* OK was UIDVALIDITY.", Err(())),
            (b"* OK \xffUIDVALIDITY\xff", Err(())),
            (b"* UIDVALIDITY", Err(())),
            (b"* 1 FETCH (FLAGS (OldUidValidityBackup))", Ok(None)),
            (
                b"* FLAGS (Old-UidValidity $UidValidity UidValidity_2)",
                Ok(None),
            ),
            (b"* FLAGS (UidValidity2 4UIDVALIDITY)", Ok(None)),
            (
                b"* OK [PERMANENTFLAGS (OldUidValidityBackup \\*)] ok",
                Ok(None),
            ),
            (b"* 1 FETCH (X \"[UIDVALIDITY 5]\")", Err(())),
            (b"h1 OK [UIDVALIDITY 5]", Ok(Some(5))),
            (b"+ OK [UIDVALIDITY 5]", Err(())),
        ];
        for &(line, expected) in cases {
            let status = line
                .strip_prefix(b"* ")
                .or_else(|| line.strip_prefix(b"h1 "));
            assert_eq!(
                uid_validity(line, status).map(|result| result.map(UidValidity::get)),
                expected,
                "{:?}",
                String::from_utf8_lossy(line)
            );
        }
    }
}
