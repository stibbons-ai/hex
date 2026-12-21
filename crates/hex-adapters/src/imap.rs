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
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::fs::MetadataExt;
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
/// Longest literal accepted outside a message body.
const MAX_LITERAL: u64 = 64 * 1024;
/// Largest password or CA file read.
const MAX_FILE: u64 = 1024 * 1024;
/// An IDLE is renewed this often (RFC 2177 asks for less than 29 minutes), which also rescans.
const IDLE_RENEWAL: Duration = Duration::from_secs(5 * 60);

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

    /// Keeps a handle on `socket` so [`Stop::trigger`] can shut it down.
    fn watch(&self, socket: &TcpStream) -> Result<(), MailError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.0 {
            return Err(MailError::Stopped);
        }
        state.1 = Some(socket.try_clone().map_err(|e| io_error("connect", &e))?);
        Ok(())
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

fn read_password(path: &Path) -> Result<Secret, SetupError> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| SetupError::Read("password_file", e.kind()))?;
    if !meta.is_file() || meta.uid() != euid() || meta.mode() & 0o077 != 0 {
        return Err(SetupError::PasswordFileNotPrivate);
    }
    let bytes = read_limited(path, "password_file")?;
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
}

impl<'a> ImapMailbox<'a> {
    /// Reads the password and trusted certificates; connects nothing yet.
    pub fn new(settings: &'a MailboxSettings, stop: &'a Stop) -> Result<Self, SetupError> {
        let password = read_password(&settings.password_file)?;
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
        })
    }

    /// The account whose deliveries this mailbox reads.
    pub fn source(&self) -> MailSource {
        MailSource::new(&self.settings.user, &self.settings.host, self.settings.port)
    }

    /// Connects, authenticates and selects INBOX, within the time bound for each step.
    pub fn open(&self) -> Result<ImapSession<'_>, MailError> {
        let socket = self.connect()?;
        self.stop.watch(&socket)?;
        let tls = ClientConnection::new(self.tls.clone(), self.settings.server_name.clone())
            .map_err(|_| connection("connect", ConnectionCause::Tls))?;
        let mut conn = Conn {
            stream: StreamOwned::new(tls, socket),
            buf: Vec::new(),
            deadline: Instant::now() + self.settings.timeout,
            stop: self.stop,
            broken: false,
        };
        let greeting = conn.response("connect", MAX_LITERAL)?;
        if !greeting.line.starts_with(b"* OK") {
            return Err(connection("connect", ConnectionCause::Protocol));
        }
        let mut session = ImapSession {
            mailbox: self,
            conn,
            tag: 0,
            validity: None,
            idle: false,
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
        match session.command("log in", &login, MAX_LITERAL)?.status {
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
        let selected = session.command("select INBOX", "SELECT INBOX", MAX_LITERAL)?;
        selected.ok("select INBOX")?;
        session.validity = selected
            .untagged
            .iter()
            .find_map(|line| response_code(line, b"* OK [UIDVALIDITY "))
            .and_then(UidValidity::new);
        if session.validity.is_none() {
            return Err(connection("select INBOX", ConnectionCause::Protocol));
        }
        Ok(session)
    }

    fn connect(&self) -> Result<TcpStream, MailError> {
        // shortcut: name resolution uses the system resolver's own time bound; bound it here
        // if a stalled resolver is ever seen.
        let addresses = (self.settings.host.as_str(), self.settings.port)
            .to_socket_addrs()
            .map_err(|e| io_error("resolve the server", &e))?;
        let mut last = connection("connect", ConnectionCause::Io(io::ErrorKind::NotFound));
        for address in addresses {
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

/// The number in a response code such as `* OK [UIDVALIDITY 42] …`.
fn response_code(line: &[u8], prefix: &[u8]) -> Option<u32> {
    let rest = line.strip_prefix(prefix)?;
    let end = rest.iter().position(|&b| b == b']')?;
    std::str::from_utf8(&rest[..end]).ok()?.parse().ok()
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

/// One untagged or continuation line, its literals in order.
struct Line {
    line: Vec<u8>,
    literals: Vec<Vec<u8>>,
}

/// A command's untagged lines and tagged status.
struct Reply {
    untagged: Vec<Vec<u8>>,
    fetched: Vec<Line>,
    status: Status,
}

impl Reply {
    fn ok(&self, during: &'static str) -> Result<(), MailError> {
        match self.status {
            Status::Ok => Ok(()),
            Status::No | Status::Bad => Err(MailError::Refused { during }),
        }
    }
}

/// The TLS connection with a read buffer and the current command's deadline.
struct Conn<'a> {
    stream: StreamOwned<ClientConnection, TcpStream>,
    buf: Vec<u8>,
    deadline: Instant,
    stop: &'a Stop,
    /// A read was cut short; the stream position is unknown.
    broken: bool,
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

    /// Reads more bytes into the buffer before the deadline.
    fn fill(&mut self, during: &'static str) -> Result<(), MailError> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            self.broken = true;
            return Err(connection(during, ConnectionCause::TimedOut));
        }
        let timeout = self.stream.sock.set_read_timeout(Some(remaining));
        timeout.map_err(|e| self.fail(during, &e))?;
        let mut chunk = [0u8; 16 * 1024];
        match self.stream.read(&mut chunk) {
            Ok(0) => {
                self.broken = true;
                Err(if self.stop.is_stopped() {
                    MailError::Stopped
                } else {
                    connection(during, ConnectionCause::Closed)
                })
            }
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(()),
            Err(e) => Err(self.fail(during, &e)),
        }
    }

    /// One line without its CRLF.
    fn line(&mut self, during: &'static str) -> Result<Vec<u8>, MailError> {
        let mut searched = 0;
        loop {
            if let Some(end) = self.buf[searched..].windows(2).position(|w| w == b"\r\n") {
                let end = searched + end;
                let line = self.buf[..end].to_vec();
                self.buf.drain(..end + 2);
                return Ok(line);
            }
            if self.buf.len() > MAX_LINE {
                self.broken = true;
                return Err(connection(during, ConnectionCause::Protocol));
            }
            searched = self.buf.len().saturating_sub(1);
            self.fill(during)?;
        }
    }

    /// One response line with its literals; a literal over `limit` ends the connection.
    fn response(&mut self, during: &'static str, limit: u64) -> Result<Line, MailError> {
        let mut line = self.line(during)?;
        let mut literals = Vec::new();
        while let Some(size) = literal_size(&line) {
            if size > limit {
                self.broken = true;
                return Err(MailError::TooLarge { size });
            }
            let size = usize::try_from(size).expect("bounded by limit");
            self.buf.reserve(size.saturating_sub(self.buf.len()));
            while self.buf.len() < size {
                self.fill(during)?;
            }
            let rest = self.buf.split_off(size);
            literals.push(std::mem::replace(&mut self.buf, rest));
            line.extend_from_slice(&self.line(during)?);
        }
        Ok(Line { line, literals })
    }
}

/// The size of a literal announced at the end of `line` (`{n}`).
fn literal_size(line: &[u8]) -> Option<u64> {
    let open = line.strip_suffix(b"}")?;
    let start = open.iter().rposition(|&b| b == b'{')?;
    std::str::from_utf8(&open[start + 1..]).ok()?.parse().ok()
}

/// A session with INBOX selected under `validity`.
pub struct ImapSession<'a> {
    mailbox: &'a ImapMailbox<'a>,
    conn: Conn<'a>,
    tag: u32,
    validity: Option<UidValidity>,
    idle: bool,
}

impl ImapSession<'_> {
    /// Sends `command` and collects the reply, all within the time bound.
    fn command(
        &mut self,
        during: &'static str,
        command: &str,
        limit: u64,
    ) -> Result<Reply, MailError> {
        let tag = self.begin(during, command)?;
        self.finish(during, &tag, limit)
    }

    /// Sends `command` under a fresh tag, which it returns, and starts its time bound.
    fn begin(&mut self, during: &'static str, command: &str) -> Result<String, MailError> {
        if self.conn.broken {
            return Err(connection(during, ConnectionCause::Closed));
        }
        self.tag += 1;
        let tag = format!("h{}", self.tag);
        self.conn.deadline = Instant::now() + self.mailbox.settings.timeout;
        self.conn
            .send(during, format!("{tag} {command}\r\n").as_bytes())?;
        Ok(tag)
    }

    /// Reads until the tagged status of `tag`.
    fn finish(&mut self, during: &'static str, tag: &str, limit: u64) -> Result<Reply, MailError> {
        let mut reply = Reply {
            untagged: Vec::new(),
            fetched: Vec::new(),
            status: Status::Ok,
        };
        loop {
            let response = self.conn.response(during, limit)?;
            let line = &response.line;
            if let Some(rest) = line
                .strip_prefix(tag.as_bytes())
                .and_then(|rest| rest.strip_prefix(b" "))
            {
                reply.status = if rest.starts_with(b"OK") {
                    Status::Ok
                } else if rest.starts_with(b"NO") {
                    Status::No
                } else if rest.starts_with(b"BAD") {
                    Status::Bad
                } else {
                    self.conn.broken = true;
                    return Err(connection(during, ConnectionCause::Protocol));
                };
                return Ok(reply);
            }
            if line.starts_with(b"* BYE") {
                self.conn.broken = true;
                return Err(connection(during, ConnectionCause::Closed));
            }
            if let Some(validity) = response_code(line, b"* OK [UIDVALIDITY ")
                && self.validity.is_some_and(|v| v.get() != validity)
            {
                // The selected UIDs are void; nothing more may be done with them.
                self.conn.broken = true;
                return Err(connection(during, ConnectionCause::Protocol));
            }
            if fetch_items(line).is_some() {
                reply.fetched.push(response);
            } else {
                reply.untagged.push(response.line);
            }
        }
    }

    fn capabilities(&mut self) -> Result<HashSet<String>, MailError> {
        let reply = self.command("read capabilities", "CAPABILITY", MAX_LITERAL)?;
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
        if self.validity == Some(delivery.validity) {
            Ok(())
        } else {
            Err(MailError::Refused { during })
        }
    }
}

/// The `FETCH (…)` item list of `* <n> FETCH (…)`.
fn fetch_items(line: &[u8]) -> Option<&[u8]> {
    let rest = line.strip_prefix(b"* ")?;
    let space = rest.iter().position(|&b| b == b' ')?;
    rest[..space].iter().all(u8::is_ascii_digit).then_some(())?;
    rest[space + 1..].strip_prefix(b"FETCH (")
}

/// A FETCH item value: an atom or number, a literal (by index), or a parenthesized list.
#[derive(Debug, PartialEq)]
enum Value<'a> {
    Atom(&'a [u8]),
    Literal(usize),
    List,
}

/// The FETCH items as `(name, value)` pairs. Quoted strings are not expected in the items hex
/// requests and end the parse.
fn fetch_pairs(items: &[u8]) -> Option<Vec<(&[u8], Value<'_>)>> {
    let mut pairs = Vec::new();
    let mut literal = 0;
    let mut i = 0;
    let token = |i: &mut usize| -> Option<&[u8]> {
        while items.get(*i) == Some(&b' ') {
            *i += 1;
        }
        let start = *i;
        let mut depth = 0;
        while let Some(&b) = items.get(*i) {
            match b {
                b'[' => depth += 1,
                b']' => depth -= 1,
                b' ' | b')' | b'(' if depth == 0 => break,
                _ => {}
            }
            *i += 1;
        }
        (*i > start).then(|| &items[start..*i])
    };
    loop {
        while items.get(i) == Some(&b' ') {
            i += 1;
        }
        if items.get(i) == Some(&b')') {
            return Some(pairs);
        }
        let name = token(&mut i)?;
        while items.get(i) == Some(&b' ') {
            i += 1;
        }
        let value = match items.get(i)? {
            b'(' => {
                let mut depth = 0;
                loop {
                    match items.get(i)? {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        b'"' => return None,
                        _ => {}
                    }
                    i += 1;
                    if depth == 0 {
                        break;
                    }
                }
                Value::List
            }
            b'"' => return None,
            _ => {
                let atom = token(&mut i)?;
                if atom.first() == Some(&b'{') {
                    literal += 1;
                    Value::Literal(literal - 1)
                } else {
                    Value::Atom(atom)
                }
            }
        };
        pairs.push((name, value));
    }
}

/// The value of the item named `name`, case-insensitively.
fn item<'a>(pairs: &'a [(&[u8], Value<'_>)], name: &str) -> Option<&'a Value<'a>> {
    pairs
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name.as_bytes()))
        .map(|(_, value)| value)
}

fn number(value: Option<&Value<'_>>) -> Option<u64> {
    match value? {
        Value::Atom(atom) => std::str::from_utf8(atom).ok()?.parse().ok(),
        _ => None,
    }
}

impl InboxSession for ImapSession<'_> {
    fn list(&mut self) -> Result<Vec<Listed>, MailError> {
        let during = "list INBOX";
        let validity = self.validity.expect("selected on open");
        let search = self.command(during, "UID SEARCH ALL", MAX_LITERAL)?;
        search.ok(during)?;
        // `UID FETCH 1:*` on an empty INBOX is an error on some servers.
        let empty = !search
            .untagged
            .iter()
            .filter_map(|line| line.strip_prefix(b"* SEARCH "))
            .any(|rest| !rest.is_empty());
        if empty {
            return Ok(Vec::new());
        }
        let sizes = self.command(during, "UID FETCH 1:* (UID RFC822.SIZE)", MAX_LITERAL)?;
        sizes.ok(during)?;
        let mut listed: Vec<Listed> = sizes
            .fetched
            .iter()
            .filter_map(|response| {
                let pairs = fetch_pairs(fetch_items(&response.line)?)?;
                let uid = u32::try_from(number(item(&pairs, "UID"))?).ok()?;
                let size = number(item(&pairs, "RFC822.SIZE"))?;
                Some(Listed {
                    delivery: MailDelivery {
                        validity,
                        uid: Uid::new(uid)?,
                    },
                    size,
                })
            })
            .collect();
        listed.sort_by_key(|listed| listed.delivery.uid);
        listed.dedup_by_key(|listed| listed.delivery.uid);
        Ok(listed)
    }

    fn fetch(&mut self, delivery: MailDelivery, limit: u64) -> Result<Vec<u8>, MailError> {
        let during = "fetch the email";
        self.selected(delivery, during)?;
        let command = format!("UID FETCH {} (UID BODY.PEEK[])", delivery.uid);
        let mut reply = self.command(during, &command, limit)?;
        reply.ok(during)?;
        let uid = u64::from(delivery.uid.get());
        for response in &mut reply.fetched {
            let Some(pairs) = fetch_items(&response.line).and_then(fetch_pairs) else {
                continue;
            };
            if number(item(&pairs, "UID")) != Some(uid) {
                continue;
            }
            if let Some(&Value::Literal(index)) = item(&pairs, "BODY[]") {
                return Ok(std::mem::take(&mut response.literals[index]));
            }
        }
        // Expunged meanwhile, or the server answered without the body.
        Err(MailError::Refused { during })
    }

    fn move_to(&mut self, delivery: MailDelivery, placement: Placement) -> Result<(), MailError> {
        let during = "move the email";
        self.selected(delivery, during)?;
        let folder = match placement {
            Placement::Accepted => &self.mailbox.settings.accepted,
            Placement::Failed => &self.mailbox.settings.failed,
        };
        let command = format!("UID MOVE {} {}", delivery.uid, quoted(folder));
        self.command(during, &command, MAX_LITERAL)?.ok(during)
    }

    fn wait(&mut self) -> Result<(), MailError> {
        if !self.idle {
            return self.poll();
        }
        let during = "wait for new mail";
        let tag = self.begin(during, "IDLE")?;
        let mut started = false;
        self.conn.deadline = Instant::now() + IDLE_RENEWAL;
        loop {
            let line = match self.conn.response(during, MAX_LITERAL) {
                Ok(response) => response.line,
                // Renewal is due: end this IDLE and rescan.
                Err(MailError::Connection {
                    cause: ConnectionCause::TimedOut,
                    ..
                }) if started => break,
                Err(e) => return Err(e),
            };
            if line.starts_with(b"+") {
                started = true;
                self.conn.deadline = Instant::now() + IDLE_RENEWAL;
            } else if line.starts_with(tag.as_bytes()) {
                // The server ended or refused the IDLE; poll rather than rescan at once.
                return self.poll();
            } else if line.starts_with(b"* BYE") {
                self.conn.broken = true;
                return Err(connection(during, ConnectionCause::Closed));
            } else if started && line.ends_with(b" EXISTS") {
                break;
            }
        }
        // A renewal timeout leaves any partial line buffered; the stream itself is intact.
        self.conn.broken = false;
        self.conn.deadline = Instant::now() + self.mailbox.settings.timeout;
        self.conn.send(during, b"DONE\r\n")?;
        self.finish(during, &tag, MAX_LITERAL)?.ok(during)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_items_are_read_by_name() {
        let line = b"* 3 FETCH (UID 17 FLAGS (\\Seen \\Flagged) RFC822.SIZE 42 BODY[] {5})";
        let pairs = fetch_pairs(fetch_items(line).unwrap()).unwrap();
        assert_eq!(number(item(&pairs, "UID")), Some(17));
        assert_eq!(number(item(&pairs, "RFC822.SIZE")), Some(42));
        assert_eq!(item(&pairs, "FLAGS"), Some(&Value::List));
        assert_eq!(item(&pairs, "BODY[]"), Some(&Value::Literal(0)));
        assert!(fetch_items(b"* OK [UIDVALIDITY 3] ok").is_none());
        assert_eq!(literal_size(b"* 1 FETCH (BODY[] {123}"), Some(123));
        assert_eq!(literal_size(b"* OK done"), None);
    }

    #[test]
    fn quoted_strings_escape_quotes_and_backslashes() {
        assert_eq!(quoted(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(
            response_code(
                b"* OK [UIDVALIDITY 3857529045] UIDs valid",
                b"* OK [UIDVALIDITY "
            ),
            Some(3_857_529_045)
        );
    }
}
