//! Local hex CLI. Talks to the running service only through its control socket.

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: hex-cli --socket <path> status";
/// Total time allowed for one status query.
const DEADLINE: Duration = Duration::from_secs(3);
/// Longest reply accepted, newline included.
const MAX_REPLY: usize = 128;

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let [flag, socket, command] = args.as_slice() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if flag != "--socket" || command != "status" {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    match status(Path::new(socket)) {
        Ok(uptime_secs) => {
            println!("hex is running (uptime {uptime_secs}s)");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("hex-cli: {e}");
            ExitCode::FAILURE
        }
    }
}

enum StatusError {
    NotRunning,
    Denied,
    NoReply,
    TimedOut,
    Unexpected,
    Io(io::ErrorKind),
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("hex is not running (nothing listens on the socket)"),
            Self::Denied => f.write_str("permission denied: the socket belongs to another user"),
            Self::NoReply => {
                f.write_str("the service closed the connection without answering (not authorized?)")
            }
            Self::TimedOut => write!(f, "no answer within {DEADLINE:?}"),
            Self::Unexpected => f.write_str("unexpected reply; is this a hex control socket?"),
            Self::Io(kind) => write!(f, "control socket: {kind}"),
        }
    }
}

fn io_error(e: io::Error) -> StatusError {
    match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => StatusError::NotRunning,
        io::ErrorKind::PermissionDenied => StatusError::Denied,
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => StatusError::TimedOut,
        kind => StatusError::Io(kind),
    }
}

/// Maps errors on an established connection. Once the service closed it, macOS fails setting
/// a timeout (EINVAL) and writing (ENOTCONN); `read_status` drains a reply still buffered
/// then. Not for `connect`: its EINVAL is a bad path.
fn closed_error(e: io::Error) -> StatusError {
    match e.kind() {
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::InvalidInput
        | io::ErrorKind::NotConnected => StatusError::NoReply,
        _ => io_error(e),
    }
}

/// Time left before `deadline`, or `TimedOut` once it has passed.
fn remaining(deadline: Instant) -> Result<Duration, StatusError> {
    Some(deadline.saturating_duration_since(Instant::now()))
        .filter(|left| !left.is_zero())
        .ok_or(StatusError::TimedOut)
}

/// Asks the service for its status; returns its uptime in seconds.
fn status(socket: &Path) -> Result<u64, StatusError> {
    let deadline = Instant::now() + DEADLINE;
    // `connect` has no timeout and blocks while a stalled service's backlog is full (Linux),
    // so it runs on a thread that is abandoned at the deadline; exiting ends it.
    let (sender, receiver) = mpsc::channel();
    let path = socket.to_owned();
    thread::spawn(move || sender.send(UnixStream::connect(path)));
    let mut stream = receiver
        .recv_timeout(remaining(deadline)?)
        .map_err(|_| StatusError::TimedOut)?
        .map_err(io_error)?;
    stream
        .set_write_timeout(Some(remaining(deadline)?))
        .and_then(|()| stream.write_all(b"status\n"))
        .map_err(closed_error)?;
    read_status(&mut stream, deadline)
}

/// Reads and parses the status reply, never blocking past `deadline`.
fn read_status(stream: &mut UnixStream, deadline: Instant) -> Result<u64, StatusError> {
    let mut buf = [0u8; MAX_REPLY];
    let mut len = 0;
    // Set once macOS refused a read timeout because the service already closed: the socket is
    // then non-blocking, so draining what it sent cannot outlast the deadline.
    let mut closed = false;
    let line = loop {
        if !closed {
            match stream.set_read_timeout(Some(remaining(deadline)?)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                    stream.set_nonblocking(true).map_err(closed_error)?;
                    closed = true;
                }
                Err(e) => return Err(closed_error(e)),
            }
        }
        match stream.read(&mut buf[len..]) {
            Ok(0) => return Err(StatusError::NoReply),
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Not closed after all, and the timeout cannot be set: give up as before.
            Err(e) if closed && e.kind() == io::ErrorKind::WouldBlock => {
                return Err(StatusError::NoReply);
            }
            Err(e) => return Err(closed_error(e)),
        }
        if let Some(end) = buf[..len].iter().position(|&b| b == b'\n') {
            break &buf[..end];
        }
        if len == MAX_REPLY {
            return Err(StatusError::Unexpected);
        }
    };
    // The reply is not echoed: only a well-formed status is shown.
    std::str::from_utf8(line)
        .ok()
        .and_then(|line| line.strip_prefix("status running uptime_secs="))
        .and_then(|secs| secs.parse().ok())
        .ok_or(StatusError::Unexpected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deadline() -> Instant {
        Instant::now() + DEADLINE
    }

    #[test]
    fn reads_a_reply_buffered_before_the_service_closed() {
        let (mut cli, mut service) = UnixStream::pair().unwrap();
        service
            .write_all(b"status running uptime_secs=42\n")
            .unwrap();
        drop(service);
        // macOS refuses setting a read timeout here (EINVAL); the reply is still readable.
        assert!(matches!(read_status(&mut cli, deadline()), Ok(42)));
    }

    #[test]
    fn a_close_without_a_reply_is_no_reply() {
        let (mut cli, service) = UnixStream::pair().unwrap();
        drop(service);
        assert!(matches!(
            read_status(&mut cli, deadline()),
            Err(StatusError::NoReply)
        ));
    }

    #[test]
    fn a_partial_reply_then_close_is_no_reply() {
        let (mut cli, mut service) = UnixStream::pair().unwrap();
        service.write_all(b"status running").unwrap();
        drop(service);
        assert!(matches!(
            read_status(&mut cli, deadline()),
            Err(StatusError::NoReply)
        ));
    }

    #[test]
    fn a_silent_service_times_out_at_the_deadline() {
        let (mut cli, _service) = UnixStream::pair().unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_millis(200);
        assert!(matches!(
            read_status(&mut cli, deadline),
            Err(StatusError::TimedOut)
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
