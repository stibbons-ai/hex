//! Local hex CLI. Talks to the running service only through its control socket.

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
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
        io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => StatusError::NoReply,
        kind => StatusError::Io(kind),
    }
}

/// Asks the service for its status; returns its uptime in seconds.
fn status(socket: &Path) -> Result<u64, StatusError> {
    let deadline = Instant::now() + DEADLINE;
    let mut stream = UnixStream::connect(socket).map_err(io_error)?;
    stream
        .set_write_timeout(Some(DEADLINE))
        .and_then(|()| stream.write_all(b"status\n"))
        .map_err(io_error)?;
    let mut buf = [0u8; MAX_REPLY];
    let mut len = 0;
    let line = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(StatusError::TimedOut);
        }
        stream.set_read_timeout(Some(remaining)).map_err(io_error)?;
        match stream.read(&mut buf[len..]) {
            Ok(0) => return Err(StatusError::NoReply),
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_error(e)),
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
