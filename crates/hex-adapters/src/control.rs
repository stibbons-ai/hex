//! The local control socket: a Unix domain socket only the service's own account can use.
//!
//! Access is restricted three ways, so no single mechanism carries it alone (macOS has
//! historically ignored socket file modes): the socket's directory must be a real directory
//! owned by the service's account with no group or other access; the socket is created mode
//! 0600 (umask during `bind`), so it is never exposed more widely; and every connection's peer
//! account is checked in code. This is an account boundary: root and other processes of the
//! same account are trusted.
//!
//! Protocol: one request line, answered by lines, then the service closes the connection.
//! `status` answers `status running uptime_secs=<n>`. Only when the service was composed with a
//! [`StartOperation`], `start <name>` answers `started <accepted|already-pending|
//! already-succeeded|already-failed> <operation id> <run id>` once the operation is durably
//! accepted. Only when it was composed with [`RecoverRuns`] (else they answer
//! `error operations-unavailable`):
//! - `failed [<after run id>]` answers `failed <n> <more|end>`, then `n` lines
//!   `<run id> <operation id> <name> <cause>`: at most
//!   [`FAILED_PAGE`](hex_application::FAILED_PAGE) failed runs in run order,
//!   after the given run; `more` means a next page starts after the last one.
//! - `inspect <run id>` answers `run <run id> <operation id> <name> <state>`, where state is
//!   `pending`, `succeeded`, `failed <cause>` or `retried <next run id> [<cause>]`.
//! - `retry <run id>` answers `retried <accepted|already> <operation id> <new run id>` once
//!   the retry is durably accepted. A run is retried at most once: repeating the request
//!   returns the same new run, even after a restart or later outcomes.
//!
//! Anything else answers one line `error <reason>`. Replies carry identities, operation names
//! and cause tokens only. Each connection is bounded by [`REQUEST_DEADLINE`] and
//! [`MAX_REQUEST`]; at most [`MAX_CONNECTIONS`] are handled at once.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use hex_application::{
    RecoverRuns, Registration, Retry, RunState, StartOperation, Started, StatusQuery,
};
use hex_domain::{OperationName, OperationState, RunId};

use crate::signal::ShutdownSignal;

/// Total time a client has to send its request.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(2);
/// Longest request line, without its newline.
pub const MAX_REQUEST: usize = 64;
/// Connections handled at once; further ones are closed unanswered.
pub const MAX_CONNECTIONS: usize = 8;

/// `sun_path` capacity, including the terminating NUL.
const SUN_PATH_LEN: usize = if cfg!(target_os = "linux") { 108 } else { 104 };

/// A validated control socket path: absolute, normalized and short enough to bind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlSocket(PathBuf);

/// Why a socket path is invalid. Never carries the path itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketPathError {
    NotAbsolute,
    NotNormalized,
    ContainsNul,
    TooLong,
}

impl fmt::Display for SocketPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAbsolute => f.write_str("must be an absolute path"),
            Self::NotNormalized => {
                f.write_str("must name a file without `.`, `..`, `//` or a trailing `/`")
            }
            Self::ContainsNul => f.write_str("must not contain a NUL character"),
            Self::TooLong => write!(f, "must be at most {} bytes", SUN_PATH_LEN - 1),
        }
    }
}

impl ControlSocket {
    pub fn parse(raw: &str) -> Result<Self, SocketPathError> {
        let path = Path::new(raw);
        if !path.is_absolute() {
            return Err(SocketPathError::NotAbsolute);
        }
        if raw.contains('\0') {
            return Err(SocketPathError::ContainsNul);
        }
        let normalized: PathBuf = path.components().collect();
        if normalized.as_os_str() != path.as_os_str()
            || path.parent().is_none()
            || path.components().any(|c| c == Component::ParentDir)
        {
            return Err(SocketPathError::NotNormalized);
        }
        if raw.len() >= SUN_PATH_LEN {
            return Err(SocketPathError::TooLong);
        }
        Ok(Self(path.to_owned()))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Why the control socket could not be bound. The caller names the socket path.
#[derive(Debug)]
pub enum EndpointError {
    DirectoryMissing,
    DirectoryNotPrivate,
    AlreadyRunning,
    Occupied,
    StrayMarker,
    Io(&'static str, io::Error),
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirectoryMissing => f.write_str(
                "its directory does not exist; create it with `mkdir -m 700` as the service's user",
            ),
            Self::DirectoryNotPrivate => f.write_str(
                "its directory must be a real directory (not a symlink) owned by the service's user \
                 with no group or other access (mode 700)",
            ),
            Self::AlreadyRunning => f.write_str("another hex service is already using it"),
            Self::Occupied => f.write_str(
                "the path is taken by something that is not a socket an earlier hex service \
                 marked as its own (a file, another program's socket, or a socket without its \
                 `<socket>.bound` link); refusing to replace it. If nothing uses it, remove it",
            ),
            Self::StrayMarker => f.write_str(
                "`<socket>.bound` exists without the socket it marks; refusing to guess whose it \
                 is. If no hex service runs, remove it",
            ),
            Self::Io(operation, e) => write!(f, "cannot {operation}: {e}"),
        }
    }
}

impl std::error::Error for EndpointError {}

/// A bound control socket. Holds `<socket>.lock` for its lifetime, so only one service binds
/// a given path, and `<socket>.bound`, a hard link to its socket that marks the socket as its
/// own; removes both when dropped, the socket only if it is still the one it bound.
pub struct Endpoint {
    listener: UnixListener,
    path: PathBuf,
    marker: PathBuf,
    /// `(dev, ino)` of the bound socket; `marker` keeps the inode from being reused.
    identity: (u64, u64),
    _lock: File,
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

fn identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

/// The path's metadata without following a symlink; `None` if nothing is there.
fn inspect(path: &Path) -> Result<Option<fs::Metadata>, EndpointError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(EndpointError::Io("inspect the path", e)),
    }
}

impl Endpoint {
    /// Binds `socket`. Call before starting threads: it briefly changes the process umask.
    pub fn bind(socket: &ControlSocket) -> Result<Self, EndpointError> {
        let path = socket.as_path();
        let dir = path.parent().expect("a validated socket path has a parent");
        match fs::symlink_metadata(dir) {
            Ok(meta) if meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o077 == 0 => {}
            Ok(_) => return Err(EndpointError::DirectoryNotPrivate),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(EndpointError::DirectoryMissing);
            }
            Err(e) => return Err(EndpointError::Io("inspect its directory", e)),
        }

        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(sibling(path, ".lock"))
            .map_err(|e| EndpointError::Io("open its lock file", e))?;
        // SAFETY: `lock` owns a valid open descriptor for the duration of the call.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(match io::Error::last_os_error() {
                e if e.kind() == io::ErrorKind::WouldBlock => EndpointError::AlreadyRunning,
                e => EndpointError::Io("lock its lock file", e),
            });
        }

        // Holding the lock, no other hex service is using the path. A socket is left over from
        // a crashed hex service only if `<socket>.bound` is a hard link to it: while that link
        // exists the inode cannot be reused, so a matching `(dev, ino)` is the same socket.
        // Liveness is never probed by connecting. Anything else is not ours to remove.
        let marker = sibling(path, ".bound");
        match (inspect(path)?, inspect(&marker)?) {
            (None, None) => {}
            (Some(found), Some(mark))
                if found.file_type().is_socket() && identity(&found) == identity(&mark) =>
            {
                fs::remove_file(path).map_err(|e| EndpointError::Io("remove a stale socket", e))?;
                fs::remove_file(&marker)
                    .map_err(|e| EndpointError::Io("remove a stale socket", e))?;
            }
            (None, Some(_)) => return Err(EndpointError::StrayMarker),
            (Some(_), _) => return Err(EndpointError::Occupied),
        }

        // SAFETY: `umask` only swaps the process file mode mask; restored right after `bind`.
        let previous = unsafe { libc::umask(0o177) };
        let bound = UnixListener::bind(path);
        // SAFETY: as above.
        unsafe { libc::umask(previous) };
        let listener = bound.map_err(|e| EndpointError::Io("bind", e))?;
        let marked = fs::hard_link(path, &marker).and_then(|()| fs::symlink_metadata(&marker));
        let identity = match marked {
            Ok(meta) => identity(&meta),
            Err(e) => {
                // Bound under the lock a moment ago, so the socket is ours.
                let _ = fs::remove_file(path);
                return Err(EndpointError::Io("mark the socket as bound", e));
            }
        };
        let endpoint = Self {
            listener,
            path: path.to_owned(),
            marker,
            identity,
            _lock: lock,
        };
        endpoint
            .listener
            .set_nonblocking(true)
            .map_err(|e| EndpointError::Io("configure the socket", e))?;
        Ok(endpoint)
    }

    /// Answers requests until `shutdown` fires, then waits for in-flight connections, each
    /// bounded by [`REQUEST_DEADLINE`], and returns. Without `starts`, `start` is unknown;
    /// without `recovery`, its requests answer that operations are unavailable.
    pub fn serve(
        &self,
        status: &(dyn StatusQuery + Sync),
        starts: Option<&(dyn StartOperation + Sync)>,
        recovery: Option<&(dyn RecoverRuns + Sync)>,
        shutdown: &ShutdownSignal,
    ) -> io::Result<()> {
        let active = AtomicUsize::new(0);
        thread::scope(|scope| {
            while wait_for_client(self.listener.as_raw_fd(), shutdown.fd())? {
                let stream = match self.listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::Interrupted
                                | io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if active.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                    crate::diagnose!(
                        "hex-server: control connection refused: {MAX_CONNECTIONS} busy"
                    );
                    continue;
                }
                let slot = Slot::take(&active);
                // The closure owns the slot, so it is released exactly once: when the handler
                // returns or unwinds, or when a failed spawn drops the closure unrun.
                let spawned = thread::Builder::new().spawn_scoped(scope, move || {
                    let _slot = slot;
                    handle(stream, status, starts, recovery);
                });
                if let Err(e) = spawned {
                    crate::diagnose!("hex-server: control connection dropped: {e}");
                }
            }
            Ok(())
        })
    }
}

/// One of the [`MAX_CONNECTIONS`] connection slots, released on drop.
struct Slot<'a>(&'a AtomicUsize);

impl<'a> Slot<'a> {
    fn take(active: &'a AtomicUsize) -> Self {
        active.fetch_add(1, Ordering::Relaxed);
        Self(active)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // Remove only what is still ours: the path may have been replaced while serving.
        for path in [&self.path, &self.marker] {
            if fs::symlink_metadata(path).is_ok_and(|meta| identity(&meta) == self.identity) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Blocks until a client is waiting (`true`) or shutdown was requested (`false`).
fn wait_for_client(listener: libc::c_int, shutdown: libc::c_int) -> io::Result<bool> {
    let mut fds = [listener, shutdown].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // SAFETY: `fds` is a valid array of two pollfd entries.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[1].revents != 0 {
            return Ok(false);
        }
        if fds[0].revents != 0 {
            return Ok(true);
        }
    }
}

fn handle(
    mut stream: UnixStream,
    status: &dyn StatusQuery,
    starts: Option<&(dyn StartOperation + Sync)>,
    recovery: Option<&(dyn RecoverRuns + Sync)>,
) {
    match peer_uid(&stream) {
        Ok(uid) if uid == euid() => {}
        Ok(uid) => {
            crate::diagnose!(
                "hex-server: control connection rejected: peer uid {uid} is not the service's"
            );
            return;
        }
        Err(e) => {
            crate::diagnose!(
                "hex-server: control connection rejected: cannot read peer account: {e}"
            );
            return;
        }
    }
    let reply = match read_request(&mut stream) {
        Ok(line) if line == b"status" => format!(
            "status running uptime_secs={}\n",
            status.status().uptime.as_secs()
        ),
        Ok(line) => match (starts, line.strip_prefix(b"start ")) {
            (Some(starts), Some(name)) => start(starts, name),
            _ => recover(recovery, &line),
        },
        Err(RequestError::TooLong) => "error request-too-long\n".into(),
        Err(e) => {
            crate::diagnose!("hex-server: control connection dropped: {e}");
            return;
        }
    };
    let sent = stream
        .set_write_timeout(Some(REQUEST_DEADLINE))
        .and_then(|()| stream.write_all(reply.as_bytes()));
    if let Err(e) = sent {
        crate::diagnose!("hex-server: control reply not sent: {}", e.kind());
    }
}

fn start(starts: &dyn StartOperation, name: &[u8]) -> String {
    let Some(name) = std::str::from_utf8(name)
        .ok()
        .and_then(|name| OperationName::parse(name).ok())
    else {
        return "error invalid-name\n".into();
    };
    match starts.start(&name) {
        Ok(Started {
            operation,
            registration,
        }) => {
            let (outcome, run) = match registration {
                Registration::Accepted { run } => ("accepted", run),
                Registration::Existing { run, state } => (
                    match state {
                        OperationState::Pending => "already-pending",
                        OperationState::Succeeded => "already-succeeded",
                        OperationState::Failed(_) => "already-failed",
                    },
                    run,
                ),
            };
            format!("started {outcome} {operation} {run}\n")
        }
        Err(e) => {
            crate::diagnose!("hex-server: start failed: {e}");
            "error unavailable\n".into()
        }
    }
}

/// Answers a recovery request, or `unknown-request` if `line` is not one.
fn recover(recovery: Option<&(dyn RecoverRuns + Sync)>, line: &[u8]) -> String {
    let (verb, arg) = match line.iter().position(|&b| b == b' ') {
        Some(space) => (&line[..space], Some(&line[space + 1..])),
        None => (line, None),
    };
    if !matches!(verb, b"failed" | b"inspect" | b"retry") {
        return "error unknown-request\n".into();
    }
    let Some(recovery) = recovery else {
        return "error operations-unavailable\n".into();
    };
    let run = match arg.map(|arg| std::str::from_utf8(arg).ok()?.parse::<RunId>().ok()) {
        None => None,
        Some(Some(run)) => Some(run),
        Some(None) => return "error invalid-run\n".into(),
    };
    match (verb, run) {
        (b"failed", after) => list_failed(recovery, after),
        (b"inspect", Some(run)) => inspect_run(recovery, run),
        (b"retry", Some(run)) => retry_run(recovery, run),
        _ => "error invalid-run\n".into(),
    }
}

/// Logs why a recovery request failed; the client only learns that it did.
fn unavailable(e: impl fmt::Display) -> String {
    crate::diagnose!("hex-server: recovery request failed: {e}");
    "error unavailable\n".into()
}

fn list_failed(recovery: &dyn RecoverRuns, after: Option<RunId>) -> String {
    let page = match recovery.failed(after) {
        Ok(page) => page,
        Err(e) => return unavailable(e),
    };
    let end = if page.more { "more" } else { "end" };
    let mut reply = format!("failed {} {end}\n", page.runs.len());
    for view in page.runs {
        let RunState::Failed(cause) = view.state else {
            unreachable!("only failed runs are listed");
        };
        reply += &format!(
            "{} {} {} {}\n",
            view.run,
            view.operation,
            view.name,
            cause.as_str()
        );
    }
    reply
}

fn inspect_run(recovery: &dyn RecoverRuns, run: RunId) -> String {
    let view = match recovery.inspect(run) {
        Ok(Some(view)) => view,
        Ok(None) => return "error unknown-run\n".into(),
        Err(e) => return unavailable(e),
    };
    let state = match view.state {
        RunState::Pending => "pending".into(),
        RunState::Succeeded => "succeeded".into(),
        RunState::Failed(cause) => format!("failed {}", cause.as_str()),
        RunState::Retried { next, cause: None } => format!("retried {next}"),
        RunState::Retried {
            next,
            cause: Some(cause),
        } => format!("retried {next} {}", cause.as_str()),
    };
    format!("run {run} {} {} {state}\n", view.operation, view.name)
}

fn retry_run(recovery: &dyn RecoverRuns, run: RunId) -> String {
    match recovery.retry(run) {
        Ok(Retry::Accepted { operation, run }) => format!("retried accepted {operation} {run}\n"),
        Ok(Retry::AlreadyRetried { operation, run }) => {
            format!("retried already {operation} {run}\n")
        }
        Ok(Retry::Pending) => "error run-pending\n".into(),
        Ok(Retry::Succeeded) => "error run-succeeded\n".into(),
        Ok(Retry::Unknown) => "error unknown-run\n".into(),
        Err(e) => unavailable(e),
    }
}

#[derive(Debug)]
enum RequestError {
    TooLong,
    TimedOut,
    Closed,
    Io(io::ErrorKind),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(f, "request longer than {MAX_REQUEST} bytes"),
            Self::TimedOut => write!(f, "no complete request within {REQUEST_DEADLINE:?}"),
            Self::Closed => f.write_str("closed before a complete request"),
            Self::Io(kind) => write!(f, "read failed: {kind}"),
        }
    }
}

/// Reads one request line within [`REQUEST_DEADLINE`] and [`MAX_REQUEST`] bytes.
fn read_request(stream: &mut UnixStream) -> Result<Vec<u8>, RequestError> {
    // Accepted sockets inherit O_NONBLOCK from the listener on macOS.
    stream
        .set_nonblocking(false)
        .map_err(|e| RequestError::Io(e.kind()))?;
    let deadline = Instant::now() + REQUEST_DEADLINE;
    let mut buf = [0u8; MAX_REQUEST + 1];
    let mut len = 0;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RequestError::TimedOut);
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|e| RequestError::Io(e.kind()))?;
        let n = match stream.read(&mut buf[len..]) {
            Ok(0) => return Err(RequestError::Closed),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(RequestError::TimedOut);
            }
            Err(e) => return Err(RequestError::Io(e.kind())),
        };
        if let Some(end) = buf[len..len + n].iter().position(|&b| b == b'\n') {
            return Ok(buf[..len + end].to_vec());
        }
        len += n;
        if len > MAX_REQUEST {
            return Err(RequestError::TooLong);
        }
    }
}

pub(crate) fn euid() -> u32 {
    // SAFETY: `geteuid` cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    // SAFETY: zeroed `ucred` is valid; `getsockopt` writes at most `len` bytes into it.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        if libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.uid)
    }
}

#[cfg(not(target_os = "linux"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: both out-pointers are valid for writes.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_paths_are_validated() {
        assert!(ControlSocket::parse("/run/hex/hex.sock").is_ok());
        let long = format!("/{}", "a".repeat(SUN_PATH_LEN));
        for (raw, want) in [
            ("hex.sock", SocketPathError::NotAbsolute),
            ("/", SocketPathError::NotNormalized),
            ("/run/hex/", SocketPathError::NotNormalized),
            ("/run//hex.sock", SocketPathError::NotNormalized),
            ("/run/./hex.sock", SocketPathError::NotNormalized),
            ("/run/../hex.sock", SocketPathError::NotNormalized),
            ("/run/hex\0.sock", SocketPathError::ContainsNul),
            (long.as_str(), SocketPathError::TooLong),
        ] {
            assert_eq!(ControlSocket::parse(raw), Err(want), "{raw:?}");
        }
    }
}
