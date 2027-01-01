//! Outbound HTTP(S) and WebSocket plumbing shared by the provider adapters: validated endpoint
//! URLs, one TLS setup trusting the system's roots, and bounded JSON calls.
//!
//! Plain `http`/`ws` is accepted only to a loopback host (local verification peers); anything
//! else must be `https`/`wss`. Calls never use a proxy from the environment and never follow
//! redirects, so credentials only ever go to the configured host. Errors carry no URL, header
//! or body.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use ureq::Agent;
use ureq::tls::{Certificate, RootCerts, TlsConfig, TlsProvider};

/// Largest response body read from a provider, in bytes.
pub const MAX_RESPONSE: u64 = 1024 * 1024;

/// A validated absolute URL: `https://host[:port][/path]`, or plain `http` to a loopback host.
/// The WebSocket form uses `wss`/`ws`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    raw: String,
    secure: bool,
    host: String,
    port: u16,
}

/// Why a URL is refused. Never carries the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    Scheme,
    PlainToRemoteHost,
    Malformed,
}

impl UrlError {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Scheme => "must use https (or http to a loopback host)",
            Self::PlainToRemoteHost => "may use plain http only to 127.0.0.1, [::1] or localhost",
            Self::Malformed => "must be an absolute URL with a host and no user info",
        }
    }
}

impl Url {
    /// An HTTP API base URL.
    pub fn http(raw: &str) -> Result<Self, UrlError> {
        Self::parse(raw, "https", "http")
    }

    /// A WebSocket URL.
    pub fn websocket(raw: &str) -> Result<Self, UrlError> {
        Self::parse(raw, "wss", "ws")
    }

    fn parse(raw: &str, secure: &str, plain: &str) -> Result<Self, UrlError> {
        if raw.is_empty() || raw.len() > 2048 || !raw.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(UrlError::Malformed);
        }
        let (scheme, rest) = raw.split_once("://").ok_or(UrlError::Malformed)?;
        let is_secure = if scheme == secure {
            true
        } else if scheme == plain {
            false
        } else {
            return Err(UrlError::Scheme);
        };
        let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
        if authority.contains('@') {
            return Err(UrlError::Malformed);
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !host.ends_with(':') && !port.ends_with(']') => {
                (host, port.parse::<u16>().map_err(|_| UrlError::Malformed)?)
            }
            _ => (authority, if is_secure { 443 } else { 80 }),
        };
        let valid_host = host == "[::1]"
            || (!host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'));
        if !valid_host || port == 0 {
            return Err(UrlError::Malformed);
        }
        if !is_secure && !matches!(host, "127.0.0.1" | "[::1]" | "localhost") {
            return Err(UrlError::PlainToRemoteHost);
        }
        Ok(Self {
            raw: raw.to_owned(),
            secure: is_secure,
            host: host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
            port,
        })
    }

    /// This URL with `/path` appended.
    pub fn join(&self, path: &str) -> String {
        format!("{}/{path}", self.raw.trim_end_matches('/'))
    }

    pub fn is_secure(&self) -> bool {
        self.secure
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

/// Why the TLS setup failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsError {
    NoTrustedRoots,
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no trusted root certificates found in the system store")
    }
}

impl std::error::Error for TlsError {}

/// TLS trusting the system's root certificates, with the aws-lc-rs crypto provider.
pub struct Tls {
    roots: Arc<Vec<Certificate<'static>>>,
    config: Arc<ClientConfig>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl Tls {
    pub fn load() -> Result<Self, TlsError> {
        // Unreadable individual certificates are skipped; only an empty store is fatal.
        let found = rustls_native_certs::load_native_certs().certs;
        let mut store = RootCertStore::empty();
        store.add_parsable_certificates(found.iter().cloned());
        if store.is_empty() {
            return Err(TlsError::NoTrustedRoots);
        }
        Ok(Self::trusting(store, &found))
    }

    /// TLS trusting no root at all: every handshake fails, for peers that never finish one.
    #[cfg(test)]
    pub(crate) fn trusting_nothing() -> Self {
        Self::trusting(RootCertStore::empty(), &[])
    }

    /// TLS trusting only `cert`, for a loopback peer presenting it.
    #[cfg(test)]
    pub(crate) fn trusting_cert(cert: rustls::pki_types::CertificateDer<'static>) -> Self {
        let mut store = RootCertStore::empty();
        store.add(cert.clone()).expect("a valid test certificate");
        Self::trusting(store, &[cert])
    }

    fn trusting(store: RootCertStore, found: &[rustls::pki_types::CertificateDer<'_>]) -> Self {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs supports the default protocol versions")
            .with_root_certificates(store)
            .with_no_client_auth();
        Self {
            roots: Arc::new(
                found
                    .iter()
                    .map(|der| Certificate::from_der(der.as_ref()).to_owned())
                    .collect(),
            ),
            config: Arc::new(config),
            provider,
        }
    }
}

/// An HTTP client whose every call, body included, ends within `timeout`.
pub fn agent(tls: Option<&Tls>, timeout: Duration) -> Agent {
    let mut config = Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .user_agent("hex");
    if let Some(tls) = tls {
        config = config.tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::Rustls)
                .root_certs(RootCerts::Specific(tls.roots.clone()))
                .unversioned_rustls_crypto_provider(tls.provider.clone())
                .build(),
        );
    }
    config.build().new_agent()
}

/// Why a call got no complete response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
    Timeout,
    Transport,
    TooLarge,
}

/// POSTs `body` as JSON with `headers` to `url`; returns the status and, only for 200,
/// at most [`MAX_RESPONSE`] bytes of body.
pub fn post_json(
    agent: &Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: &serde_json::Value,
) -> Result<(u16, Vec<u8>), CallError> {
    let body = serde_json::to_vec(body).expect("JSON values serialize");
    post_json_bytes(agent, url, headers, &body)
}

pub(crate) fn post_json_bytes(
    agent: &Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<(u16, Vec<u8>), CallError> {
    let mut request = agent
        .post(url)
        .header("content-type", "application/json; charset=utf-8");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let classify = |e: ureq::Error| match e {
        ureq::Error::Timeout(_) => CallError::Timeout,
        ureq::Error::BodyExceedsLimit(_) => CallError::TooLarge,
        _ => CallError::Transport,
    };
    let mut response = request.send(body).map_err(classify)?;
    let status = response.status().as_u16();
    if status != 200 {
        return Ok((status, Vec::new()));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE)
        .read_to_vec()
        .map_err(classify)?;
    Ok((status, body))
}

/// Longest a connecting read or write waits before giving the caller a chance to give up.
const POLL: Duration = Duration::from_millis(250);

/// The one helper thread a connection attempt resolves and connects on. Name resolution has
/// no timeout of its own, so an abandoned helper may outlive its attempt; while it does, the
/// next attempt fails at once instead of starting another thread.
#[derive(Default)]
pub struct Dialer(Option<JoinHandle<()>>);

/// A WebSocket transport: TCP, with TLS for `wss`. While connecting, every read and write
/// fails with `TimedOut` once the deadline has passed, and with `WouldBlock` after about
/// [`POLL`], so a stalled or trickling peer cannot hold the caller.
pub struct Stream(Inner);

enum Inner {
    Plain(Socket),
    Tls(Box<StreamOwned<ClientConnection, Socket>>),
}

/// The TCP connection. rustls loops on it until its handshake completes, so the connecting
/// limits are enforced here, per raw read and write, not only per call on [`Stream`].
struct Socket {
    tcp: TcpStream,
    /// Set while connecting.
    deadline: Option<Instant>,
    /// When the current call on [`Stream`] has had its [`POLL`].
    turn_ends: Instant,
}

impl Socket {
    fn check(&self) -> io::Result<()> {
        let Some(deadline) = self.deadline else {
            return Ok(());
        };
        let now = Instant::now();
        if now >= deadline {
            Err(io::ErrorKind::TimedOut.into())
        } else if now >= self.turn_ends {
            Err(io::ErrorKind::WouldBlock.into())
        } else {
            Ok(())
        }
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        self.tcp.read(buf)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.check()?;
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

impl Stream {
    /// Connects to `url`'s host by `deadline`, name resolution included; fails with
    /// `Interrupted` as soon as `cancelled` returns true.
    pub fn connect(
        url: &Url,
        tls: Option<&Tls>,
        deadline: Instant,
        dialer: &mut Dialer,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        let refused = |what| io::Error::new(io::ErrorKind::Unsupported, what);
        if dialer
            .0
            .as_ref()
            .is_some_and(|helper| !helper.is_finished())
        {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        let (sent, dialed) = mpsc::channel();
        let (host, port) = (url.host.clone(), url.port);
        dialer.0 = Some(thread::spawn(move || {
            let _ = sent.send(dial(&host, port, deadline));
        }));
        let tcp = loop {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match dialed.recv_timeout(left.min(POLL)) {
                Ok(tcp) => break tcp?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(io::ErrorKind::Other.into()),
            }
        };
        tcp.set_read_timeout(Some(POLL))?;
        tcp.set_write_timeout(Some(POLL))?;
        tcp.set_nodelay(true)?;
        let socket = Socket {
            tcp,
            deadline: Some(deadline),
            turn_ends: deadline,
        };
        let inner = if url.secure {
            let tls = tls.ok_or_else(|| refused("TLS is not configured"))?;
            let name = ServerName::try_from(url.host.clone())
                .map_err(|_| refused("not a TLS server name"))?;
            let connection = ClientConnection::new(tls.config.clone(), name)
                .map_err(|_| refused("TLS setup failed"))?;
            Inner::Tls(Box::new(StreamOwned::new(connection, socket)))
        } else {
            Inner::Plain(socket)
        };
        Ok(Self(inner))
    }

    /// Ends connecting: no deadline any more, and each read and write waits at most `read` and
    /// `write`.
    pub fn established(&mut self, read: Duration, write: Duration) -> io::Result<()> {
        let socket = self.socket();
        socket.deadline = None;
        socket.tcp.set_read_timeout(Some(read))?;
        socket.tcp.set_write_timeout(Some(write))
    }

    fn socket(&mut self) -> &mut Socket {
        match &mut self.0 {
            Inner::Plain(socket) => socket,
            Inner::Tls(tls) => &mut tls.sock,
        }
    }

    /// Starts a read or write: while connecting, it gets [`POLL`] (plus one raw wait).
    fn turn(&mut self) -> &mut Inner {
        self.socket().turn_ends = Instant::now() + POLL;
        &mut self.0
    }
}

/// Resolves `host` and connects to its first reachable address by `deadline`.
fn dial(host: &str, port: u16, deadline: Instant) -> io::Result<TcpStream> {
    let mut last = io::Error::from(io::ErrorKind::NotFound);
    for addr in (host, port).to_socket_addrs()? {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match TcpStream::connect_timeout(&addr, left) {
            Ok(tcp) => return Ok(tcp),
            Err(e) => last = e,
        }
    }
    Err(last)
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.turn() {
            Inner::Plain(s) => s.read(buf),
            Inner::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.turn() {
            Inner::Plain(s) => s.write(buf),
            Inner::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.turn() {
            Inner::Plain(s) => s.flush(),
            Inner::Tls(s) => s.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    use rustls::CertificateError;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use rustls::{ServerConfig, ServerConnection};

    use super::*;

    /// A self-signed `localhost` certificate (valid until 2126) and its key, for loopback only.
    const CERT: &str = include_str!("../tests/fixtures/localhost.cert.pem");
    const KEY: &str = include_str!("../tests/fixtures/localhost.key.pem");

    type TlsServer = StreamOwned<ServerConnection, TcpStream>;

    /// Serves one TLS connection on loopback with the fixture certificate; returns its port
    /// and client TLS trusting only that certificate.
    fn tls_peer(serve: impl FnOnce(TlsServer) + Send + 'static) -> (u16, Tls) {
        let cert = CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap();
        let key = PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let connection = ServerConnection::new(Arc::new(config)).unwrap();
            serve(StreamOwned::new(connection, tcp));
        });
        (port, Tls::trusting_cert(cert))
    }

    /// Like [`tls_peer`], but the peer first finishes its handshake and reports whether it
    /// completed. Only then does it `serve`, exactly like a trusted peer, so a client that skips
    /// its certificate check gets a full answer.
    fn reporting_tls_peer(
        serve: impl FnOnce(TlsServer) + Send + 'static,
    ) -> (u16, Tls, mpsc::Receiver<bool>) {
        let (sent, reported) = mpsc::channel();
        let (port, tls) = tls_peer(move |mut tls| {
            while tls.conn.is_handshaking() {
                if tls.conn.complete_io(&mut tls.sock).is_err() {
                    let _ = sent.send(false);
                    return;
                }
            }
            let _ = sent.send(true);
            serve(tls);
        });
        (port, tls, reported)
    }

    /// Answers one JSON call to `{"q":1}` with `{"ok":true}`.
    fn answer_json(mut tls: TlsServer) {
        let mut reader = BufReader::new(&mut tls);
        let (mut line, mut length) = (String::new(), 0);
        while reader.read_line(&mut line).unwrap() > 2 {
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                length = n.trim().parse().unwrap();
            }
            line.clear();
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(body, br#"{"q":1}"#);
        let reply = r#"{"ok":true}"#;
        write!(
            tls,
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
        tls.conn.send_close_notify();
        tls.flush().unwrap();
    }

    /// Whether a certificate check failed the expected way.
    type Expected = fn(&CertificateError) -> bool;

    /// Certificate checks that must fail: the host to call, whether the client trusts the
    /// fixture certificate, and the error the client must see. The fixture names only
    /// `localhost`, so reaching it by IP must fail even when it is trusted.
    fn invalid_certificates() -> [(&'static str, bool, Expected); 2] {
        [
            ("localhost", false, |e| {
                matches!(e, CertificateError::UnknownIssuer)
            }),
            ("127.0.0.1", true, |e| {
                matches!(
                    e,
                    CertificateError::NotValidForName
                        | CertificateError::NotValidForNameContext { .. }
                )
            }),
        ]
    }

    /// The certificate check a TLS I/O error reports, if that is what failed.
    fn certificate_error(e: &io::Error) -> Option<&CertificateError> {
        match e.get_ref()?.downcast_ref::<rustls::Error>()? {
            rustls::Error::InvalidCertificate(e) => Some(e),
            _ => None,
        }
    }

    #[test]
    fn json_calls_complete_a_tls_handshake() {
        let (port, tls) = tls_peer(answer_json);
        let called = post_json(
            &agent(Some(&tls), Duration::from_secs(5)),
            &format!("https://localhost:{port}/api/x"),
            &[],
            &serde_json::json!({"q": 1}),
        );
        assert_eq!(called, Ok((200, br#"{"ok":true}"#.to_vec())));
    }

    #[test]
    fn json_calls_end_by_their_deadline_on_a_stalled_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sent, partial) = mpsc::channel();
        thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&tcp);
            let (mut line, mut length) = (String::new(), 0);
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                    length = n.trim().parse().unwrap();
                }
                line.clear();
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            // Valid headers and a declared length, then only part of the body.
            tcp.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{\"ok\":")
                .unwrap();
            tcp.flush().unwrap();
            let _ = sent.send(());
            // Bounded even if the client never gives up.
            thread::sleep(Duration::from_secs(5));
        });
        let deadline = Duration::from_millis(500);
        let started = Instant::now();
        let called = post_json(
            &agent(None, deadline),
            &format!("http://127.0.0.1:{port}/api/x"),
            &[],
            &serde_json::json!({"q": 1}),
        );
        let elapsed = started.elapsed();
        assert_eq!(partial.try_recv(), Ok(()), "partial response not sent");
        assert_eq!(called, Err(CallError::Timeout));
        assert!(elapsed < 2 * deadline, "{elapsed:?}");
    }

    #[test]
    fn json_calls_refuse_an_untrusted_or_misnamed_certificate() {
        for (host, trusted, expected) in invalid_certificates() {
            let (port, fixture, completed) = reporting_tls_peer(answer_json);
            let tls = if trusted {
                fixture
            } else {
                Tls::trusting_nothing()
            };
            // The agent `post_json` uses, called directly to see why it failed.
            let called = agent(Some(&tls), Duration::from_secs(5))
                .post(format!("https://{host}:{port}/api/x"))
                .header("content-type", "application/json")
                .send(&br#"{"q":1}"#[..]);
            match called {
                Err(ureq::Error::Io(e)) if certificate_error(&e).is_some_and(expected) => {}
                other => panic!("{host}: {:?}", other.map(|r| r.status())),
            }
            assert_eq!(
                completed.recv_timeout(Duration::from_secs(5)),
                Ok(false),
                "{host}"
            );
        }
    }

    #[test]
    fn websockets_complete_a_tls_handshake() {
        let (port, tls) = tls_peer(|tls| {
            let mut socket = tungstenite::accept(tls).unwrap();
            let message = socket.read().unwrap();
            socket.send(message).unwrap();
        });
        let url = Url::websocket(&format!("wss://localhost:{port}/link")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = Stream::connect(&url, Some(&tls), deadline, &mut Dialer::default(), &|| {
            false
        })
        .unwrap();
        let mut handshake = tungstenite::client::client(url.as_str(), stream);
        let mut socket = loop {
            match handshake {
                Ok((socket, _)) => break socket,
                Err(tungstenite::HandshakeError::Interrupted(mid)) => handshake = mid.handshake(),
                Err(tungstenite::HandshakeError::Failure(e)) => panic!("handshake: {e}"),
            }
        };
        socket
            .get_mut()
            .established(Duration::from_secs(5), Duration::from_secs(5))
            .unwrap();
        socket.send(tungstenite::Message::text("over TLS")).unwrap();
        assert_eq!(
            socket.read().unwrap(),
            tungstenite::Message::text("over TLS")
        );
    }

    #[test]
    fn websockets_refuse_an_untrusted_or_misnamed_certificate() {
        for (host, trusted, expected) in invalid_certificates() {
            let (port, fixture, completed) = reporting_tls_peer(|tls| {
                let mut socket = tungstenite::accept(tls).unwrap();
                socket.send(tungstenite::Message::text("served")).unwrap();
            });
            let tls = if trusted {
                fixture
            } else {
                Tls::trusting_nothing()
            };
            let url = Url::websocket(&format!("wss://{host}:{port}/link")).unwrap();
            let started = Instant::now();
            let deadline = started + Duration::from_secs(5);
            let stream =
                Stream::connect(&url, Some(&tls), deadline, &mut Dialer::default(), &|| {
                    false
                })
                .unwrap();
            let mut handshake = tungstenite::client::client(url.as_str(), stream);
            let failed = loop {
                match handshake {
                    Ok(_) => panic!("{host}: handshake completed"),
                    Err(tungstenite::HandshakeError::Interrupted(mid)) => {
                        handshake = mid.handshake()
                    }
                    Err(tungstenite::HandshakeError::Failure(e)) => break e,
                }
            };
            let tungstenite::Error::Io(e) = failed else {
                panic!("{host}: {failed}")
            };
            assert!(certificate_error(&e).is_some_and(expected), "{host}: {e}");
            // Refused at once, not ended by the deadline.
            assert!(started.elapsed() < Duration::from_secs(2), "{host}");
            assert_eq!(
                completed.recv_timeout(Duration::from_secs(5)),
                Ok(false),
                "{host}"
            );
        }
    }

    #[test]
    fn an_established_stream_outlives_its_connect_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::websocket(&format!(
            "ws://127.0.0.1:{}/link",
            listener.local_addr().unwrap().port()
        ))
        .unwrap();
        thread::spawn(move || {
            let mut socket = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            let message = socket.read().unwrap();
            socket.send(message).unwrap();
        });
        let deadline = Instant::now() + Duration::from_millis(300);
        let stream =
            Stream::connect(&url, None, deadline, &mut Dialer::default(), &|| false).unwrap();
        let mut handshake = tungstenite::client::client(url.as_str(), stream);
        let mut socket = loop {
            match handshake {
                Ok((socket, _)) => break socket,
                Err(tungstenite::HandshakeError::Interrupted(mid)) => handshake = mid.handshake(),
                Err(tungstenite::HandshakeError::Failure(e)) => panic!("handshake: {e}"),
            }
        };
        socket
            .get_mut()
            .established(Duration::from_secs(5), Duration::from_secs(5))
            .unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(Instant::now() > deadline);
        socket.send(tungstenite::Message::text("later")).unwrap();
        assert_eq!(socket.read().unwrap(), tungstenite::Message::text("later"));
    }

    #[test]
    fn urls_are_secure_or_loopback() {
        let url = Url::http("https://slack.com/api/").unwrap();
        assert_eq!(
            url.join("chat.postMessage"),
            "https://slack.com/api/chat.postMessage"
        );
        assert!(url.is_secure());
        assert_eq!((url.host.as_str(), url.port), ("slack.com", 443));
        let local = Url::http("http://127.0.0.1:8080").unwrap();
        assert_eq!((local.host.as_str(), local.port), ("127.0.0.1", 8080));
        let v6 = Url::websocket("ws://[::1]:9/link?ticket=1").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("::1", 9));
        assert_eq!(
            Url::websocket("wss://wss.slack.com/link/?ticket=1")
                .unwrap()
                .port,
            443
        );

        for (raw, want) in [
            ("http://slack.com/api", UrlError::PlainToRemoteHost),
            (
                "http://127.0.0.1.evil.example/",
                UrlError::PlainToRemoteHost,
            ),
            ("http://10.0.0.1/link", UrlError::PlainToRemoteHost),
            ("ftp://slack.com", UrlError::Scheme),
            ("wss://slack.com", UrlError::Scheme),
            ("https://", UrlError::Malformed),
            ("https://user:pw@slack.com", UrlError::Malformed),
            ("https://slack.com:0", UrlError::Malformed),
            ("https://slack.com:99999", UrlError::Malformed),
            ("https://sla ck.com", UrlError::Malformed),
            ("slack.com/api", UrlError::Malformed),
        ] {
            assert_eq!(Url::http(raw).err(), Some(want), "{raw}");
        }
    }

    #[test]
    fn a_stuck_earlier_attempt_blocks_new_ones_without_another_thread() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::websocket(&format!(
            "ws://127.0.0.1:{}",
            listener.local_addr().unwrap().port()
        ))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stuck = Dialer(Some(thread::spawn(|| {
            thread::sleep(Duration::from_secs(2))
        })));
        let busy = Stream::connect(&url, None, deadline, &mut stuck, &|| false);
        assert_eq!(
            busy.err().map(|e| e.kind()),
            Some(io::ErrorKind::ResourceBusy)
        );

        let mut dialer = Dialer::default();
        let cancelled = Stream::connect(&url, None, deadline, &mut dialer, &|| true);
        assert_eq!(
            cancelled.err().map(|e| e.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        // Once the helper is done, the next attempt connects.
        dialer.0.take().unwrap().join().unwrap();
        assert!(Stream::connect(&url, None, deadline, &mut dialer, &|| false).is_ok());
    }
}
