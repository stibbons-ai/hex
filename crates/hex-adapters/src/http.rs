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
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs supports the default protocol versions")
            .with_root_certificates(store)
            .with_no_client_auth();
        Ok(Self {
            roots: Arc::new(
                found
                    .iter()
                    .map(|der| Certificate::from_der(der.as_ref()).to_owned())
                    .collect(),
            ),
            config: Arc::new(config),
            provider,
        })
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

/// POSTs `body` as JSON with `headers` to `url`; returns the status and at most
/// [`MAX_RESPONSE`] bytes of body.
pub fn post_json(
    agent: &Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: &serde_json::Value,
) -> Result<(u16, Vec<u8>), CallError> {
    let body = serde_json::to_vec(body).expect("JSON values serialize");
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
    let mut response = request.send(&body[..]).map_err(classify)?;
    let status = response.status().as_u16();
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
/// fails with `TimedOut` once the deadline has passed, and with `WouldBlock` after waiting
/// [`POLL`], so a stalled or trickling peer cannot hold the caller.
pub struct Stream {
    inner: Inner,
    deadline: Option<Instant>,
}

enum Inner {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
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
        let inner = if url.secure {
            let tls = tls.ok_or_else(|| refused("TLS is not configured"))?;
            let name = ServerName::try_from(url.host.clone())
                .map_err(|_| refused("not a TLS server name"))?;
            let connection = ClientConnection::new(tls.config.clone(), name)
                .map_err(|_| refused("TLS setup failed"))?;
            Inner::Tls(Box::new(StreamOwned::new(connection, tcp)))
        } else {
            Inner::Plain(tcp)
        };
        Ok(Self {
            inner,
            deadline: Some(deadline),
        })
    }

    /// Ends connecting: no deadline any more, and each read and write waits at most `read` and
    /// `write`.
    pub fn established(&mut self, read: Duration, write: Duration) -> io::Result<()> {
        self.deadline = None;
        let tcp = match &self.inner {
            Inner::Plain(tcp) => tcp,
            Inner::Tls(tls) => &tls.sock,
        };
        tcp.set_read_timeout(Some(read))?;
        tcp.set_write_timeout(Some(write))
    }

    fn within_deadline(&self) -> io::Result<()> {
        match self.deadline {
            Some(deadline) if Instant::now() >= deadline => Err(io::ErrorKind::TimedOut.into()),
            _ => Ok(()),
        }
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
        self.within_deadline()?;
        match &mut self.inner {
            Inner::Plain(s) => s.read(buf),
            Inner::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.within_deadline()?;
        match &mut self.inner {
            Inner::Plain(s) => s.write(buf),
            Inner::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.within_deadline()?;
        match &mut self.inner {
            Inner::Plain(s) => s.flush(),
            Inner::Tls(s) => s.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
