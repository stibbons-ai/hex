//! Shared bounded implicit TLS transport for mail protocols.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use hex_application::{ConnectionCause, MailError};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

/// Largest password or CA file read.
const MAX_FILE: u64 = 1024 * 1024;
/// Least average transfer rate, in bytes per second, a command must keep once its
/// `timeout_secs` are spent: each credited byte (TLS bytes read or SMTP body bytes written)
/// extends its deadline by `1 / MIN_RATE` s.
const MIN_RATE: u64 = 16 * 1024;
/// How soon an interruptible connect notices [`Stop`].
const STOP_CHECK: Duration = Duration::from_millis(50);

/// Wakes workers and shuts down their open connections.
#[derive(Default)]
pub struct Stop {
    state: Mutex<(bool, Vec<TcpStream>)>,
    woken: Condvar,
}

impl Stop {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trigger(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.0 = true;
        for socket in state.1.drain(..) {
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
        let socket = socket.try_clone().map_err(|e| io_error("connect", &e))?;
        let fd = socket.as_raw_fd();
        state.1.push(socket);
        Ok(Watched(self, fd))
    }

    pub(crate) fn check(&self) -> Result<(), MailError> {
        if self.is_stopped() {
            Err(MailError::Stopped)
        } else {
            Ok(())
        }
    }
}

/// Closes [`Stop`]'s handle on a connection's socket when the connection ends, so the server
/// sees it closed without waiting for the next connection or for Stop.
struct Watched<'a>(&'a Stop, RawFd);

impl Drop for Watched<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.1.retain(|socket| socket.as_raw_fd() != self.1);
    }
}

/// A password read from a private file; never printed.
pub(crate) struct Secret(pub(crate) String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Why a mail connection could not be set up. Names files by setting, never by content.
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

fn read_limited(path: &Path, regular_ca: bool) -> Result<Vec<u8>, SetupError> {
    let read = |e: io::Error| SetupError::Read("ca_file", e.kind());
    let file = if regular_ca {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(read)?;
        if !file.metadata().map_err(read)?.is_file() {
            return Err(SetupError::InvalidCaFile);
        }
        file
    } else {
        File::open(path).map_err(read)?
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE).read_to_end(&mut bytes).map_err(read)?;
    Ok(bytes)
}

/// The password in `path`, a private file of the account `owner`. The opened file itself is
/// checked, so a path changed meanwhile cannot substitute another; a symlink as the last
/// component is refused, and a FIFO opens without blocking and is refused too.
pub(crate) fn read_password(path: &Path, owner: u32) -> Result<Secret, SetupError> {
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

pub(crate) fn client_config(
    ca_file: Option<&Path>,
    regular_ca: bool,
) -> Result<Arc<ClientConfig>, SetupError> {
    let mut roots = RootCertStore::empty();
    match ca_file {
        Some(path) => {
            let pem = read_limited(path, regular_ca)?;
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
    // only for lacking post-quantum key exchange, which IMAP and SMTP servers do not require.
    // shortcut: classical key exchange; switch to aws-lc-rs once post-quantum TLS matters.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|_| SetupError::Tls)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(tls))
}

#[cfg(test)]
pub(crate) fn fixture_server_config() -> Arc<rustls::ServerConfig> {
    use rustls::pki_types::PrivateKeyDer;

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../hex-server/tests/fixtures/tls");
    let certs = CertificateDer::pem_file_iter(fixtures.join("server.pem"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(fixtures.join("server.key")).unwrap();
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    )
}

/// What bounds connecting and writing, chosen once per connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    /// [`Stop`] waits for a running name resolution or connect attempt; a write is bounded
    /// only by the socket's timeout.
    Blocking,
    /// [`Stop`] ends the caller's wait for name resolution or connection; the running step
    /// finishes on its own thread. Every write also keeps the current [`Budget`].
    Interruptible,
}

/// Runs [`connect`] on its own thread, so [`Stop`] need not wait for the step under way.
/// Once abandoned, the thread ends after that step and its socket is dropped.
fn connect_interruptibly(
    host: &str,
    port: u16,
    timeout: Duration,
    stop: &Stop,
) -> Result<TcpStream, MailError> {
    stop.check()?;
    let (connected, result) = mpsc::sync_channel(1);
    let abandon = Arc::new(Stop::new());
    let (host, abandoned) = (host.to_owned(), abandon.clone());
    thread::Builder::new()
        .spawn(move || {
            let _ = connected.send(connect(&host, port, timeout, &abandoned));
        })
        .map_err(|e| io_error("connect", &e))?;
    wait_for_connect(result, stop, &abandon)
}

fn wait_for_connect(
    result: mpsc::Receiver<Result<TcpStream, MailError>>,
    stop: &Stop,
    abandon: &Stop,
) -> Result<TcpStream, MailError> {
    loop {
        match result.recv_timeout(STOP_CHECK) {
            Ok(connected) => {
                stop.check()?;
                return connected;
            }
            Err(RecvTimeoutError::Timeout) => stop.check().inspect_err(|_| abandon.trigger())?,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io_error("connect", &io::ErrorKind::Other.into()));
            }
        }
    }
}

// Tries each resolved address in turn. `stop` is checked before resolving and before each
// address, but cannot interrupt the step under way: the running name resolution, or one
// connect attempt of at most `timeout`. [`connect_interruptibly`] does not wait for it.
fn connect(host: &str, port: u16, timeout: Duration, stop: &Stop) -> Result<TcpStream, MailError> {
    stop.check()?;
    // shortcut: name resolution uses the system resolver's own time bound; bound it here
    // if a stalled resolver is ever seen.
    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|e| io_error("resolve the server", &e))?;
    let mut last = connection("connect", ConnectionCause::Io(io::ErrorKind::NotFound));
    for address in addresses {
        stop.check()?;
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(socket) => {
                socket
                    .set_write_timeout(Some(timeout))
                    .map_err(|e| io_error("connect", &e))?;
                return Ok(socket);
            }
            Err(e) => last = io_error("connect", &e),
        }
    }
    Err(last)
}

pub(crate) fn connection(during: &'static str, cause: ConnectionCause) -> MailError {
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

/// A command's time bounds: each I/O waits at most `quiet`. The deadline starts `timeout`
/// ahead and advances by `1 / MIN_RATE` s per credited byte (TLS reads or SMTP body
/// writes), up to a fixed cap of `timeout` plus the initial byte allowance's earned time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Budget {
    quiet: Duration,
    deadline: Instant,
    cap: Instant,
}

impl Budget {
    /// From `now`: `timeout` of silence or in total, extended for up to `bytes` credited.
    pub(crate) fn new(now: Instant, timeout: Duration, bytes: u64) -> Self {
        let deadline = now + timeout;
        Self {
            quiet: timeout,
            deadline,
            cap: deadline + earned(bytes),
        }
    }

    pub(crate) fn advance(&mut self, bytes: usize) {
        self.deadline = (self.deadline + earned(bytes as u64)).min(self.cap);
    }

    /// How long the next read or bounded write may wait from `now`; zero past the deadline.
    pub(crate) fn wait(&self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now).min(self.quiet)
    }
}

/// The time `bytes` earn at [`MIN_RATE`].
fn earned(bytes: u64) -> Duration {
    Duration::from_secs(bytes / MIN_RATE)
        + Duration::from_micros((bytes % MIN_RATE) * 1_000_000 / MIN_RATE)
}

/// Where the received bytes stand in TLS record framing; rustls does not expose whether it
/// holds part of a record.
#[derive(Default)]
struct Framing {
    /// Header bytes received of the current record; zero between records.
    header: u8,
    /// Payload bytes missing once the header is complete. Its last two bytes hold the length.
    missing: u16,
}

impl Framing {
    fn advance(&mut self, mut bytes: &[u8]) {
        while let [first, rest @ ..] = bytes {
            if self.header < 5 {
                self.header += 1;
                self.missing = self.missing << 8 | u16::from(*first);
                bytes = rest;
            } else {
                let n = bytes.len().min(self.missing.into());
                self.missing -= n as u16;
                bytes = &bytes[n..];
            }
            if self.header == 5 && self.missing == 0 {
                self.header = 0;
            }
        }
    }
}

/// Reads from the socket, following the record framing.
struct Framed<'a>(&'a mut TcpStream, &'a mut Framing);

impl Read for Framed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.advance(&buf[..n]);
        Ok(n)
    }
}

/// The TLS connection with a read buffer and the current command's time bounds.
pub(crate) struct Transport<'a> {
    pub(crate) stream: StreamOwned<ClientConnection, TcpStream>,
    pub(crate) buf: Vec<u8>,
    pub(crate) budget: Budget,
    stop: &'a Stop,
    _watched: Watched<'a>,
    policy: Policy,
    framing: Framing,
    /// The connection can no longer be used.
    pub(crate) broken: bool,
}

impl<'a> Transport<'a> {
    pub(crate) fn open(
        host: &str,
        port: u16,
        timeout: Duration,
        server_name: ServerName<'static>,
        tls: Arc<ClientConfig>,
        stop: &'a Stop,
        policy: Policy,
    ) -> Result<Self, MailError> {
        let socket = match policy {
            Policy::Blocking => connect(host, port, timeout, stop)?,
            Policy::Interruptible => connect_interruptibly(host, port, timeout, stop)?,
        };
        let watched = stop.watch(&socket)?;
        let tls = ClientConnection::new(tls, server_name)
            .map_err(|_| connection("connect", ConnectionCause::Tls))?;
        Ok(Self {
            stream: StreamOwned::new(tls, socket),
            buf: Vec::new(),
            budget: Budget::new(Instant::now(), timeout, 0),
            stop,
            _watched: watched,
            policy,
            framing: Framing::default(),
            broken: false,
        })
    }

    fn fail(&mut self, during: &'static str, e: &io::Error) -> MailError {
        self.broken = true;
        if self.stop.is_stopped() {
            MailError::Stopped
        } else {
            io_error(during, e)
        }
    }

    pub(crate) fn send(&mut self, during: &'static str, bytes: &[u8]) -> Result<(), MailError> {
        let sent = self
            .stream
            .write_all(bytes)
            .and_then(|()| self.stream.flush());
        sent.map_err(|e| self.fail(during, &e))
    }

    /// Writes a bounded chunk. `started` distinguishes failing before any socket write.
    pub(crate) fn send_bounded(
        &mut self,
        during: &'static str,
        mut bytes: &[u8],
        started: &mut bool,
    ) -> Result<(), MailError> {
        self.stop.check()?;
        while !bytes.is_empty() {
            let n = self
                .stream
                .conn
                .writer()
                .write(bytes)
                .map_err(|e| self.fail(during, &e))?;
            if n == 0 {
                return Err(self.fail(during, &io::ErrorKind::WriteZero.into()));
            }
            bytes = &bytes[n..];
            while self.stream.conn.wants_write() {
                self.write_tls(during, started)?;
            }
        }
        Ok(())
    }

    fn write_tls(&mut self, during: &'static str, started: &mut bool) -> Result<(), MailError> {
        let bounded = self.policy == Policy::Interruptible;
        if bounded {
            self.stop.check()?;
            let remaining = self.budget.wait(Instant::now());
            if remaining.is_zero() {
                return Err(self.fail(during, &io::ErrorKind::TimedOut.into()));
            }
            self.stream
                .sock
                .set_write_timeout(Some(remaining))
                .map_err(|e| self.fail(during, &e))?;
        }
        *started = true;
        match self.stream.conn.write_tls(&mut self.stream.sock) {
            Ok(0) if bounded => Err(self.fail(during, &io::ErrorKind::WriteZero.into())),
            Ok(_) => Ok(()),
            Err(error) => Err(self.fail(during, &error)),
        }
    }

    /// Reads more plaintext within the time bounds. A probe returns false if the socket
    /// would block; an interruptible connection first waits for the rest of a partial record.
    /// TLS is driven one read at a time, even while one record trickles in.
    pub(crate) fn fill(&mut self, during: &'static str, probe: bool) -> Result<bool, MailError> {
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
                self.write_tls(during, &mut false)?;
            }
            let remaining = self.budget.wait(Instant::now());
            if remaining.is_zero() {
                self.broken = true;
                return Err(connection(during, ConnectionCause::TimedOut));
            }
            let partial = self.policy == Policy::Interruptible && self.framing.header != 0;
            let nonblocking = probe && !partial;
            let mode = if nonblocking {
                self.stream.sock.set_nonblocking(true)
            } else {
                self.stream.sock.set_read_timeout(Some(remaining))
            };
            mode.map_err(|e| self.fail(during, &e))?;
            let mut socket = Framed(&mut self.stream.sock, &mut self.framing);
            let read = self.stream.conn.read_tls(&mut socket);
            if nonblocking {
                self.stream
                    .sock
                    .set_nonblocking(false)
                    .map_err(|e| self.fail(during, &e))?;
            }
            match read {
                Ok(0) => return Err(self.closed(during)),
                Err(e) if nonblocking && e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Ok(n) => self.budget.advance(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(self.fail(during, &e)),
            }
            if self.stream.conn.process_new_packets().is_err() {
                // Tell the server why, as rustls's own stream does.
                let _ = self.write_tls(during, &mut false);
                let e = io::Error::from(io::ErrorKind::InvalidData);
                return Err(self.fail(during, &e));
            }
        }
    }

    pub(crate) fn closed(&mut self, during: &'static str) -> MailError {
        self.broken = true;
        if self.stop.is_stopped() {
            MailError::Stopped
        } else {
            connection(during, ConnectionCause::Closed)
        }
    }

    /// One line without its CRLF. A bare CR or LF could hide a response, so it ends the connection.
    pub(crate) fn line(
        &mut self,
        during: &'static str,
        max_line: usize,
    ) -> Result<Vec<u8>, MailError> {
        let mut searched = 0;
        loop {
            if let Some(end) = self.buf[searched..].windows(2).position(|w| w == b"\r\n") {
                let end = searched + end;
                if end > max_line || self.buf[..end].iter().any(|b| matches!(b, b'\r' | b'\n')) {
                    self.broken = true;
                    return Err(connection(during, ConnectionCause::Protocol));
                }
                let line = self.buf[..end].to_vec();
                self.buf.drain(..end + 2);
                return Ok(line);
            }
            if self.buf.strip_suffix(b"\r").unwrap_or(&self.buf).len() > max_line {
                self.broken = true;
                return Err(connection(during, ConnectionCause::Protocol));
            }
            searched = self.buf.len().saturating_sub(1);
            self.fill(during, false)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn registering_a_socket_after_stop_refuses_it() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let stop = Stop::new();
        stop.trigger();
        assert!(matches!(stop.watch(&socket), Err(MailError::Stopped)));
    }

    #[test]
    fn a_connected_socket_already_queued_when_stopped_is_not_returned() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (connected, result) = mpsc::sync_channel(1);
        connected.send(Ok(socket)).unwrap();
        let stop = Stop::new();
        stop.trigger();
        assert!(matches!(
            wait_for_connect(result, &stop, &Stop::new()),
            Err(MailError::Stopped)
        ));
    }

    #[test]
    fn a_lost_connector_returns_a_connect_error_promptly() {
        let (connected, result) = mpsc::sync_channel(1);
        drop(connected);
        let start = Instant::now();
        let error = wait_for_connect(result, &Stop::new(), &Stop::new()).unwrap_err();
        assert!(
            matches!(
                error,
                MailError::Connection {
                    during: "connect",
                    cause: ConnectionCause::Io(io::ErrorKind::Other),
                }
            ),
            "{error:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn an_interruptible_tls_write_without_pending_bytes_fails_after_starting() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ca =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../hex-server/tests/fixtures/tls/ca.pem");
        let stop = Stop::new();
        let mut transport = Transport::open(
            "127.0.0.1",
            listener.local_addr().unwrap().port(),
            Duration::from_secs(1),
            ServerName::try_from("127.0.0.1").unwrap(),
            client_config(Some(&ca), true).unwrap(),
            &stop,
            Policy::Interruptible,
        )
        .unwrap();
        // Drain the ClientHello so write_tls has no bytes left to write.
        assert!(transport.stream.conn.write_tls(&mut io::sink()).unwrap() > 0);
        let mut started = false;
        let error = transport.write_tls("test write", &mut started).unwrap_err();
        assert!(
            matches!(
                error,
                MailError::Connection {
                    during: "test write",
                    cause: ConnectionCause::Io(io::ErrorKind::WriteZero),
                }
            ),
            "{error:?}"
        );
        assert!(started);
    }

    #[test]
    fn secret_debug_redacts_the_password() {
        let secret = Secret("SENTINEL-smtp-password".into());
        assert!(!format!("{secret:?}").contains(&secret.0));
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
        budget.advance(MIN_RATE as usize * 3);
        assert_eq!(budget.wait(start + 2 * second), second);
        assert_eq!(budget.wait(start + 3 * second + second / 2), second / 2);
        assert_eq!(budget.wait(start + 4 * second), Duration::ZERO);
        // The cap: 1 s plus 4 s earned at most, however much arrives.
        budget.advance(MIN_RATE as usize * 10);
        assert_eq!(budget.deadline, start + 5 * second);
        assert_eq!(budget.wait(start + 5 * second), Duration::ZERO);
        assert_eq!(earned(MIN_RATE / 2), second / 2);
    }
}
