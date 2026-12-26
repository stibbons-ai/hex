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

const USAGE: &str = "usage: hex-cli --socket <path> <command>
commands:
  status                  whether the service runs
  failed [--after <run>]  failed runs, 16 at a time, oldest first
  inspect <run>           one run: its operation, state and failure cause
  retry <run>             retry a failed run; repeating it never retries a run twice";
/// Total time allowed for one request.
const DEADLINE: Duration = Duration::from_secs(3);
/// Longest reply accepted: a full page of failed runs fits.
const MAX_REPLY: usize = 4096;

enum Command<'a> {
    Status,
    Failed { after: Option<&'a str> },
    Inspect(&'a str),
    Retry(&'a str),
}

impl Command<'_> {
    fn request(&self) -> String {
        match self {
            Self::Status => "status\n".into(),
            Self::Failed { after: None } => "failed\n".into(),
            Self::Failed { after: Some(run) } => format!("failed {run}\n"),
            Self::Inspect(run) => format!("inspect {run}\n"),
            Self::Retry(run) => format!("retry {run}\n"),
        }
    }
}

/// The socket and command, if `args` are valid. Run IDs must look like one: the service
/// checks them fully.
fn parse(args: &[OsString]) -> Option<(&Path, Command<'_>)> {
    let [flag, socket, command @ ..] = args else {
        return None;
    };
    fn run(arg: &OsString) -> Option<&str> {
        arg.to_str().filter(|arg| is_id(arg, "run_"))
    }
    let command = match command {
        [c] if c == "status" => Command::Status,
        [c] if c == "failed" => Command::Failed { after: None },
        [c, flag, after] if c == "failed" && flag == "--after" => Command::Failed {
            after: Some(run(after)?),
        },
        [c, id] if c == "inspect" => Command::Inspect(run(id)?),
        [c, id] if c == "retry" => Command::Retry(run(id)?),
        _ => return None,
    };
    (flag == "--socket").then_some((Path::new(socket), command))
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let Some((socket, command)) = parse(&args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let deadline = Instant::now() + DEADLINE;
    // A failure before sending leaves nothing the service could have accepted.
    let (result, sent) = match connect(socket, deadline) {
        Ok(mut stream) => (
            exchange(&mut stream, &command.request(), deadline)
                .and_then(|reply| render(&command, &reply)),
            true,
        ),
        Err(e) => (Err(e), false),
    };
    match result {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("hex-cli: {e}");
            let uncertain = matches!(
                e,
                ClientError::NoReply
                    | ClientError::TimedOut
                    | ClientError::Unexpected
                    | ClientError::Io(_)
                    | ClientError::Unavailable
            );
            if sent && uncertain && matches!(command, Command::Retry(_)) {
                eprintln!(
                    "hex-cli: the retry may have been accepted; repeat the same command to find \
                     out: it never retries a run twice"
                );
            }
            ExitCode::FAILURE
        }
    }
}

enum ClientError {
    NotRunning,
    Denied,
    NoReply,
    TimedOut,
    Unexpected,
    Io(io::ErrorKind),
    /// The service failed while answering; a retry may have committed before that.
    Unavailable,
    /// The service refused the request, for this reason.
    Refused(&'static str),
}

impl fmt::Display for ClientError {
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
            Self::Unavailable => {
                f.write_str("the service could not answer; its log names the cause")
            }
            Self::Refused(reason) => f.write_str(reason),
        }
    }
}

fn io_error(e: io::Error) -> ClientError {
    match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ClientError::NotRunning,
        io::ErrorKind::PermissionDenied => ClientError::Denied,
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => ClientError::TimedOut,
        kind => ClientError::Io(kind),
    }
}

/// Maps errors on an established connection. Once the service closed it, macOS fails setting
/// a timeout (EINVAL) and writing (ENOTCONN); `read_reply` drains a reply still buffered
/// then. Also for setting the write timeout on a just-connected stream, but not for
/// `UnixStream::connect` itself: its EINVAL is a bad path.
fn closed_error(e: io::Error) -> ClientError {
    match e.kind() {
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::InvalidInput
        | io::ErrorKind::NotConnected => ClientError::NoReply,
        _ => io_error(e),
    }
}

/// Time left before `deadline`, or `TimedOut` once it has passed.
fn remaining(deadline: Instant) -> Result<Duration, ClientError> {
    Some(deadline.saturating_duration_since(Instant::now()))
        .filter(|left| !left.is_zero())
        .ok_or(ClientError::TimedOut)
}

/// Connects to `socket`, ready to send before `deadline`.
fn connect(socket: &Path, deadline: Instant) -> Result<UnixStream, ClientError> {
    // `connect` has no timeout and blocks while a stalled service's backlog is full (Linux),
    // so it runs on a thread that is abandoned at the deadline; exiting ends it.
    let (sender, receiver) = mpsc::channel();
    let path = socket.to_owned();
    thread::spawn(move || sender.send(UnixStream::connect(path)));
    let stream = receiver
        .recv_timeout(remaining(deadline)?)
        .map_err(|_| ClientError::TimedOut)?
        .map_err(io_error)?;
    stream
        .set_write_timeout(Some(remaining(deadline)?))
        .map_err(closed_error)?;
    Ok(stream)
}

/// Sends `request` and returns the service's whole reply, before `deadline`.
fn exchange(
    stream: &mut UnixStream,
    request: &str,
    deadline: Instant,
) -> Result<String, ClientError> {
    stream.write_all(request.as_bytes()).map_err(closed_error)?;
    read_reply(stream, deadline)
}

/// Reads the reply until the service closes the connection, never blocking past `deadline`.
/// Returns it only if it is lines of printable ASCII.
fn read_reply(stream: &mut UnixStream, deadline: Instant) -> Result<String, ClientError> {
    let mut buf = vec![0u8; MAX_REPLY + 1];
    let mut len = 0;
    // Set once macOS refused a read timeout because the service already closed: the socket is
    // then non-blocking, so draining what it sent cannot outlast the deadline.
    let mut closed = false;
    loop {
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
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Not closed after all, and the timeout cannot be set: give up as before.
            Err(e) if closed && e.kind() == io::ErrorKind::WouldBlock => {
                return Err(ClientError::NoReply);
            }
            Err(e) => return Err(closed_error(e)),
        }
        if len > MAX_REPLY {
            return Err(ClientError::Unexpected);
        }
    }
    buf.truncate(len);
    if !buf.ends_with(b"\n") {
        return Err(ClientError::NoReply);
    }
    if !buf
        .iter()
        .all(|&b| b == b'\n' || (b' '..=b'~').contains(&b))
    {
        return Err(ClientError::Unexpected);
    }
    String::from_utf8(buf).map_err(|_| ClientError::Unexpected)
}

/// A `<prefix><lowercase hyphenated UUID>` token, the shape of a hex identity.
fn is_id(token: &str, prefix: &str) -> bool {
    token.strip_prefix(prefix).is_some_and(|uuid| {
        uuid.len() == 36
            && uuid.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
            })
    })
}

fn is_name(token: &str) -> bool {
    (1..=32).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// What a failure cause means, and what to do about it.
fn cause(token: &str) -> Option<(&'static str, &'static str)> {
    match token {
        "unauthorized" => Some(("credentials refused", "renew them, then retry the run")),
        "rejected" => Some(("request rejected", "correct its cause, then retry the run")),
        _ => None,
    }
}

/// A failure cause with what to do about it.
fn advice(token: &str) -> Option<String> {
    cause(token).map(|(cause, action)| format!("{cause}; {action}"))
}

/// Shows the reply to `command`. Only well-formed replies are shown, rebuilt from validated
/// tokens: the reply itself is never echoed.
fn render(command: &Command<'_>, reply: &str) -> Result<String, ClientError> {
    let mut lines = reply.lines();
    let first: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
    if let ["error", reason] = first[..] {
        return Err(refused(reason));
    }
    let shown = match (command, &first[..]) {
        (Command::Status, ["status", "running", uptime]) => uptime
            .strip_prefix("uptime_secs=")
            .and_then(|secs| secs.parse::<u64>().ok())
            .map(|secs| format!("hex is running (uptime {secs}s)\n")),
        (Command::Failed { .. }, ["failed", count, end]) => failed_runs(count, end, &mut lines),
        (Command::Inspect(_), ["run", run, operation, name, state @ ..])
            if is_id(run, "run_") && is_id(operation, "op_") && is_name(name) =>
        {
            run_state(state).map(|state| format!("{run} {name} ({operation}): {state}\n"))
        }
        (Command::Retry(failed), ["retried", outcome, operation, run])
            if is_id(operation, "op_") && is_id(run, "run_") =>
        {
            match *outcome {
                "accepted" => Some(format!("{failed} is retried as {run} ({operation})\n")),
                "already" => Some(format!(
                    "{failed} was already retried as {run} ({operation}); nothing changed\n"
                )),
                _ => None,
            }
        }
        _ => None,
    };
    // Every line must have been consumed.
    shown
        .filter(|_| lines.next().is_none())
        .ok_or(ClientError::Unexpected)
}

fn refused(reason: &str) -> ClientError {
    ClientError::Refused(match reason {
        "operations-unavailable" => "this hex service runs no operations; nothing to recover",
        "unknown-run" => "no such run",
        "invalid-run" => "not a run ID",
        "run-pending" => "the run is still pending; only a failed run can be retried",
        "run-succeeded" => "the run succeeded; there is nothing to retry",
        "unavailable" => return ClientError::Unavailable,
        "unknown-request" => "the service does not know this command",
        _ => return ClientError::Unexpected,
    })
}

/// A page of failed runs: `count` lines from `lines`, then a hint if more follow.
fn failed_runs<'a>(
    count: &str,
    end: &str,
    lines: &mut impl Iterator<Item = &'a str>,
) -> Option<String> {
    let count: usize = count.parse().ok()?;
    let more = match end {
        "more" => true,
        "end" => false,
        _ => return None,
    };
    let mut shown = String::new();
    let mut last = None;
    for _ in 0..count {
        let line: Vec<&str> = lines.next()?.split(' ').collect();
        let [run, operation, name, token] = line[..] else {
            return None;
        };
        if !(is_id(run, "run_") && is_id(operation, "op_") && is_name(name)) {
            return None;
        }
        shown += &format!("{run} {name} ({operation}): {}\n", advice(token)?);
        last = Some(run);
    }
    match (more, last) {
        (false, None) => shown += "no failed runs\n",
        (false, Some(_)) => {}
        (true, Some(last)) => {
            shown += &format!("more failed runs follow: `failed --after {last}`\n");
        }
        (true, None) => return None,
    }
    Some(shown)
}

/// A run's state from the tokens after its name.
fn run_state(state: &[&str]) -> Option<String> {
    Some(match *state {
        ["pending"] => "pending".into(),
        ["succeeded"] => "succeeded".into(),
        ["failed", token] => format!("failed: {}", advice(token)?),
        ["retried", next] if is_id(next, "run_") => format!("retried as {next}"),
        ["retried", next, token] if is_id(next, "run_") => {
            format!("failed: {}; retried as {next}", cause(token)?.0)
        }
        _ => return None,
    })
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
        assert!(matches!(
            read_reply(&mut cli, deadline()).as_deref(),
            Ok("status running uptime_secs=42\n")
        ));
    }

    #[test]
    fn a_close_without_a_reply_is_no_reply() {
        let (mut cli, service) = UnixStream::pair().unwrap();
        drop(service);
        assert!(matches!(
            read_reply(&mut cli, deadline()),
            Err(ClientError::NoReply)
        ));
    }

    #[test]
    fn a_partial_reply_then_close_is_no_reply() {
        let (mut cli, mut service) = UnixStream::pair().unwrap();
        service.write_all(b"status running").unwrap();
        drop(service);
        assert!(matches!(
            read_reply(&mut cli, deadline()),
            Err(ClientError::NoReply)
        ));
    }

    #[test]
    fn a_silent_service_times_out_at_the_deadline() {
        let (mut cli, _service) = UnixStream::pair().unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_millis(200);
        assert!(matches!(
            read_reply(&mut cli, deadline),
            Err(ClientError::TimedOut)
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn an_overlong_reply_is_refused() {
        let (mut cli, mut service) = UnixStream::pair().unwrap();
        let writer = thread::spawn(move || {
            let _ = service.write_all(&[b'x'; MAX_REPLY + 1]);
        });
        assert!(matches!(
            read_reply(&mut cli, deadline()),
            Err(ClientError::Unexpected)
        ));
        drop(cli);
        writer.join().unwrap();
    }

    const RUN: &str = "run_01890a5d-ac96-774b-bcce-b302099a8057";
    const NEXT: &str = "run_01890a5d-ac96-774b-bcce-b302099a8058";
    const OP: &str = "op_01890a5d-ac96-574b-bcce-b302099a8057";

    #[test]
    fn listing_pages_are_shown_whole_or_not_at_all() {
        let failed = Command::Failed { after: None };
        let page = format!("failed 1 more\n{RUN} {OP} alpha rejected\n");
        assert_eq!(
            render(&failed, &page).ok().unwrap(),
            format!(
                "{RUN} alpha ({OP}): request rejected; correct its cause, then retry the run\n\
                 more failed runs follow: `failed --after {RUN}`\n"
            )
        );
        assert_eq!(
            render(&failed, "failed 0 end\n").ok().unwrap(),
            "no failed runs\n"
        );
        for broken in [
            // Fewer, more or malformed lines than announced, or an unknown cause.
            "failed 2 end\n".to_owned() + &format!("{RUN} {OP} alpha rejected\n"),
            format!("failed 0 end\n{RUN} {OP} alpha rejected\n"),
            format!("failed 1 end\n{RUN} {OP} Alpha rejected\n"),
            format!("failed 1 end\n{RUN} {OP} alpha SENTINEL\n"),
            "failed 0 more\n".into(),
        ] {
            assert!(
                matches!(render(&failed, &broken), Err(ClientError::Unexpected)),
                "{broken}"
            );
        }
    }

    #[test]
    fn run_states_and_refusals_are_shown() {
        let inspect = Command::Inspect(RUN);
        for (state, shown) in [
            ("pending".to_owned(), "pending".to_owned()),
            (
                "failed unauthorized".into(),
                "failed: credentials refused; renew them, then retry the run".into(),
            ),
            (
                format!("retried {NEXT} rejected"),
                format!("failed: request rejected; retried as {NEXT}"),
            ),
            (format!("retried {NEXT}"), format!("retried as {NEXT}")),
        ] {
            let reply = format!("run {RUN} {OP} alpha {state}\n");
            assert_eq!(
                render(&inspect, &reply).ok().unwrap(),
                format!("{RUN} alpha ({OP}): {shown}\n")
            );
        }
        let retry = Command::Retry(RUN);
        assert_eq!(
            render(&retry, &format!("retried already {OP} {NEXT}\n"))
                .ok()
                .unwrap(),
            format!("{RUN} was already retried as {NEXT} ({OP}); nothing changed\n")
        );
        assert!(matches!(
            render(&retry, "error run-succeeded\n"),
            Err(ClientError::Refused(
                "the run succeeded; there is nothing to retry"
            ))
        ));
        assert!(matches!(
            render(&retry, "error SENTINEL\n"),
            Err(ClientError::Unexpected)
        ));
    }
}
