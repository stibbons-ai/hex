//! Implicit TLS SMTP submission, one unchanged Document and one envelope recipient.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hex_application::forwarding::{SendCause, SendDocument, SendError};
use hex_application::{ConnectionCause, Document, MailError};
use hex_domain::{DocumentId, ForwardingTarget, OccurredAt};
use mail_parser::DateTime;
use rustls::ClientConfig;

use crate::config::ForwardingSettings;
use crate::control::euid;
use crate::mail_transport::{
    Budget, Policy, Secret, SetupError, Stop, Transport, client_config, connection, read_password,
};

const MAX_LINE: usize = 510; // RFC 5321 §4.5.3.1.5, excluding CRLF
const MAX_REPLY: usize = 16 * 1024;
const BOUNDARY: &str = "hex-document";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Greeting,
    Ehlo,
    Auth,
    Mail,
    Rcpt,
    Data,
    End,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Self::Greeting => "SMTP greeting",
            Self::Ehlo => "SMTP EHLO",
            Self::Auth => "SMTP AUTH",
            Self::Mail => "SMTP MAIL FROM",
            Self::Rcpt => "SMTP RCPT TO",
            Self::Data => "SMTP DATA",
            Self::End => "SMTP end of DATA",
        }
    }
}

pub struct Smtp<'a> {
    settings: &'a ForwardingSettings,
    password: Secret,
    tls: Arc<ClientConfig>,
    stop: &'a Stop,
}

impl<'a> Smtp<'a> {
    /// Reads files before SQLite takes its process-owned locks; connects nothing yet.
    pub fn new(settings: &'a ForwardingSettings, stop: &'a Stop) -> Result<Self, SetupError> {
        let password = read_password(&settings.connection.password_file, euid())?;
        let tls = client_config(settings.connection.ca_file.as_deref(), true)?;
        Ok(Self {
            settings,
            password,
            tls,
            stop,
        })
    }

    pub fn target(&self) -> ForwardingTarget {
        self.settings.target
    }
}

impl SendDocument for Smtp<'_> {
    fn send(
        &self,
        id: DocumentId,
        document: &Document<'_>,
        at: OccurredAt,
    ) -> Result<(), SendError> {
        let settings = &self.settings.connection;
        let tx = Transport::open(
            &settings.host,
            settings.port,
            settings.timeout,
            settings.server_name.clone(),
            self.tls.clone(),
            self.stop,
            Policy::Interruptible,
        )
        .map_err(transient)?;
        let mut session = Session {
            tx,
            timeout: settings.timeout,
        };
        session.expect(Stage::Greeting, |code| code == 220)?;
        session.command(Stage::Ehlo, b"EHLO [127.0.0.1]\r\n", |code| code == 250)?;

        let mut plain = Vec::with_capacity(settings.user.len() + self.password.0.len() + 2);
        plain.push(0);
        plain.extend_from_slice(settings.user.as_bytes());
        plain.push(0);
        plain.extend_from_slice(self.password.0.as_bytes());
        let mut auth = String::from("AUTH PLAIN ");
        STANDARD.encode_string(plain, &mut auth);
        auth.push_str("\r\n");
        if auth.len() <= MAX_LINE + 2 {
            session.command(Stage::Auth, auth.as_bytes(), |code| code == 235)?;
        } else {
            // RFC 4954 §4: omit an initial response that would exceed the command limit.
            session.command(Stage::Auth, b"AUTH PLAIN\r\n", |code| code == 334)?;
            session.command(
                Stage::Auth,
                &auth.as_bytes()["AUTH PLAIN ".len()..],
                |code| code == 235,
            )?;
        }
        session.command(
            Stage::Mail,
            format!("MAIL FROM:<{}>\r\n", self.settings.from.as_str()).as_bytes(),
            positive,
        )?;
        session.command(
            Stage::Rcpt,
            format!("RCPT TO:<{}>\r\n", self.settings.to.as_str()).as_bytes(),
            positive,
        )?;
        session.command(Stage::Data, b"DATA\r\n", |code| code == 354)?;

        // All generated DATA lines start with something other than '.', including encoded names.
        let mime = document.kind.as_mime();
        let date = DateTime::from_timestamp((at.unix_millis() / 1000) as i64).to_rfc822();
        let header = format!(
            "From: {}\r\nTo: {}\r\nSubject: hex: Document {id}\r\nDate: {date}\r\n\
            Message-ID: <{id}.{}@hex.invalid>\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/mixed; boundary=\"{BOUNDARY}\"\r\n\r\n\
            --{BOUNDARY}\r\nContent-Type: text/plain; charset=us-ascii\r\n\r\nForwarded by hex.\r\n\
            --{BOUNDARY}\r\nContent-Type: {mime}\r\nContent-Transfer-Encoding: base64\r\n\
            Content-Disposition: attachment",
            self.settings.from.as_str(),
            self.settings.to.as_str(),
            self.settings.target
        );
        let default_name;
        let name = match document.name.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => name,
            None => {
                default_name = format!("{id}.{}", mime.split_once('/').expect("media type").1);
                &default_name
            }
        };
        // The fixed cap allows for the encoded message, including name escapes and headers.
        // Body writes and TLS bytes read during the pre-marker probe both earn time to that cap.
        session.start_budget(2 * document.bytes.len() as u64 + 6 * name.len() as u64 + 2048);
        session.body(header.as_bytes())?;
        filename(name, |line| session.body(line))?;
        session.body(b"\r\n\r\n")?;
        let mut encoded = [0; 78 * 128];
        for chunk in document.bytes.chunks(57 * 128) {
            let mut used = 0;
            for raw in chunk.chunks(57) {
                let size = STANDARD
                    .encode_slice(raw, &mut encoded[used..used + 76])
                    .expect("base64 line capacity");
                used += size;
                encoded[used..used + 2].copy_from_slice(b"\r\n");
                used += 2;
            }
            session.body(&encoded[..used])?;
        }
        session.body(format!("--{BOUNDARY}--\r\n").as_bytes())?;
        session.complete(self.settings.final_reply_timeout)?;
        session.tx.budget = Budget::new(Instant::now(), Duration::from_secs(1), 0);
        let _ = session
            .tx
            .send_bounded("SMTP QUIT", b"QUIT\r\n", &mut false);
        Ok(())
    }
}

fn filename<E>(name: &str, mut emit: impl FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
    if name.len() <= 60
        && !name.contains("=?")
        && name
            .bytes()
            .all(|b| (0x20..0x7f).contains(&b) && !matches!(b, b'"' | b'\\'))
    {
        return emit(format!(";\r\n filename=\"{name}\"").as_bytes());
    }
    // Never bisect a UTF-8 character or its percent escapes across continuation fields.
    let mut line = String::with_capacity(80);
    let mut tail = name;
    for i in 0.. {
        line.clear();
        write!(line, ";\r\n filename*{i}*=").expect("writing to String");
        if i == 0 {
            line.push_str("utf-8''");
        }
        let mut end = tail.len().min(17);
        while !tail.is_char_boundary(end) {
            end -= 1;
        }
        for byte in tail[..end].bytes() {
            write!(line, "%{byte:02X}").expect("writing to String");
        }
        emit(line.as_bytes())?;
        tail = &tail[end..];
        if tail.is_empty() {
            break;
        }
    }
    Ok(())
}

struct Session<'a> {
    tx: Transport<'a>,
    timeout: Duration,
}

impl Session<'_> {
    fn start_budget(&mut self, max_bytes: u64) {
        self.tx.budget = Budget::new(Instant::now(), self.timeout, max_bytes);
    }

    fn command(
        &mut self,
        stage: Stage,
        bytes: &[u8],
        accepted: impl FnOnce(u16) -> bool,
    ) -> Result<(), SendError> {
        self.start_budget(0);
        self.tx
            .send_bounded(stage.label(), bytes, &mut false)
            .map_err(transient)?;
        self.expect(stage, accepted)
    }

    fn body(&mut self, bytes: &[u8]) -> Result<(), SendError> {
        self.tx
            .send_bounded("SMTP message", bytes, &mut false)
            .map_err(transient)?;
        self.tx.budget.advance(bytes.len());
        Ok(())
    }

    fn complete(&mut self, final_reply_timeout: Duration) -> Result<(), SendError> {
        let stage = Stage::End.label();
        // Known limit: a reply of which no byte had been received at this probe looks like the
        // final one.
        if !self.tx.buf.is_empty() || self.tx.fill(stage, true).map_err(transient)? {
            return Err(transient(connection(stage, ConnectionCause::Protocol)));
        }
        let mut started = false;
        self.tx
            .send_bounded(stage, b".\r\n", &mut started)
            .map_err(|error| wire_error(error, started))?;
        self.tx.budget = Budget::new(Instant::now(), final_reply_timeout, 0);
        self.expect(Stage::End, positive)
    }

    fn expect(
        &mut self,
        stage: Stage,
        accepted: impl FnOnce(u16) -> bool,
    ) -> Result<(), SendError> {
        let final_reply = stage == Stage::End;
        let label = stage.label();
        let code = self
            .reply(label)
            .map_err(|error| wire_error(error, final_reply))?;
        if accepted(code) {
            // We never pipeline. Buffered replies cannot belong to a command not yet sent.
            if !final_reply && !self.tx.buf.is_empty() {
                return Err(transient(connection(label, ConnectionCause::Protocol)));
            }
            return Ok(());
        }
        let reply = SendCause::Reply { stage: label, code };
        Err(match code / 100 {
            4 => SendError::Transient(reply),
            5 if stage == Stage::Auth && matches!(code, 530 | 534 | 535 | 538) => {
                SendError::Unauthorized { stage: label, code }
            }
            5 if final_reply => SendError::Rejected { stage: label, code },
            5 => SendError::TargetRefused { stage: label, code },
            _ if final_reply => SendError::Uncertain(reply),
            _ => SendError::Transient(reply),
        })
    }

    fn reply(&mut self, stage: &'static str) -> Result<u16, MailError> {
        let protocol = || connection(stage, ConnectionCause::Protocol);
        let mut total = 0;
        let mut first = None;
        loop {
            let line = self.tx.line(stage, MAX_LINE)?;
            total += line.len() + 2;
            let [a @ b'2'..=b'5', b @ b'0'..=b'5', c @ b'0'..=b'9', tail @ ..] = line.as_slice()
            else {
                return Err(protocol());
            };
            let code = u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0');
            if total > MAX_REPLY || *first.get_or_insert(code) != code {
                return Err(protocol());
            }
            let text_ok = |text: &[u8]| text.iter().all(|b| matches!(b, b'\t' | b' '..=b'~'));
            match tail {
                [b'-', text @ ..] if text_ok(text) => {}
                [] => return Ok(code),
                [b' ', text @ ..] if text_ok(text) => return Ok(code),
                _ => return Err(protocol()),
            }
        }
    }
}

fn positive(code: u16) -> bool {
    code / 100 == 2
}

fn transient(error: MailError) -> SendError {
    wire_error(error, false)
}

fn wire_error(error: MailError, uncertain: bool) -> SendError {
    let cause = SendCause::Connection(error);
    if uncertain {
        SendError::Uncertain(cause)
    } else {
        SendError::Transient(cause)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::os::fd::AsRawFd;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use rustls::pki_types::ServerName;
    use rustls::{ServerConnection, StreamOwned};

    use super::*;
    use crate::mail_transport::fixture_server_config;

    const TIMEOUT: Duration = Duration::from_secs(1);

    /// Shrinks a kernel buffer, so that little unread data blocks the writer.
    fn shrink(socket: &impl AsRawFd, option: libc::c_int) {
        let size: libc::c_int = 8 * 1024;
        // SAFETY: a live socket and a pointer to one `c_int` of the stated length.
        let set = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw const size).cast(),
                size_of_val(&size) as libc::socklen_t,
            )
        };
        assert_eq!(set, 0);
    }

    /// A session past its greeting, over real TLS; `serve` then owns the server's end.
    fn greeted(
        stop: &Stop,
        policy: Policy,
        serve: impl FnOnce(StreamOwned<ServerConnection, TcpStream>) + Send + 'static,
    ) -> Session<'_> {
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../hex-server/tests/fixtures/tls");
        let tls = fixture_server_config();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        shrink(&listener, libc::SO_RCVBUF);
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let socket = listener.accept().unwrap().0;
            let tls = ServerConnection::new(tls).unwrap();
            let mut stream = StreamOwned::new(tls, socket);
            stream.write_all(b"220 ready\r\n").unwrap();
            serve(stream);
        });
        let tx = Transport::open(
            "127.0.0.1",
            port,
            TIMEOUT,
            ServerName::try_from("127.0.0.1").unwrap(),
            client_config(Some(&fixtures.join("ca.pem")), true).unwrap(),
            stop,
            policy,
        )
        .unwrap();
        shrink(&tx.stream.sock, libc::SO_SNDBUF);
        let mut session = Session {
            tx,
            timeout: TIMEOUT,
        };
        session.expect(Stage::Greeting, |code| code == 220).unwrap();
        session.start_budget(0);
        session
    }

    type Fault = fn(&mut Session<'_>, &Stop);

    /// A session with `fault`. The server neither answers nor closes until the returned
    /// sender is dropped.
    fn faulty(stop: &Stop, fault: Fault) -> (Session<'_>, mpsc::Sender<()>) {
        let (over, wait) = mpsc::channel::<()>();
        let mut session = greeted(stop, Policy::Interruptible, move |_stream| {
            let _ = wait.recv();
        });
        fault(&mut session, stop);
        (session, over)
    }

    #[test]
    fn the_marker_is_uncertain_only_once_its_write_was_tried() {
        let expired: Fault = |session, _| {
            session.tx.budget = Budget::new(Instant::now(), Duration::ZERO, 0);
        };
        let stopped: Fault = |_, stop| stop.trigger();
        let broken: Fault = |session, _| {
            session.tx.stream.sock.shutdown(Shutdown::Write).unwrap();
        };
        let full: Fault = |session, _| session.tx.stream.conn.set_buffer_limit(Some(0));
        let end = Stage::End.label();
        let timed_out = connection(end, ConnectionCause::TimedOut);
        let pipe = ConnectionCause::Io(io::ErrorKind::BrokenPipe);
        let zero = ConnectionCause::Io(io::ErrorKind::WriteZero);
        for (fault, tried, cause) in [
            (expired, false, timed_out),
            (stopped, false, MailError::Stopped),
            (full, false, connection(end, zero)),
            (broken, true, connection(end, pipe)),
        ] {
            let cause = format!("{cause:?}");

            let stop = Stop::new();
            let (mut session, _over) = faulty(&stop, fault);
            let mut started = false;
            let error = session
                .tx
                .send_bounded(end, b".\r\n", &mut started)
                .unwrap_err();
            assert_eq!((started, format!("{error:?}")), (tried, cause.clone()));

            let stop = Stop::new();
            let (mut session, _over) = faulty(&stop, fault);
            let error = session.complete(TIMEOUT).unwrap_err();
            let actual = match (tried, error) {
                (true, SendError::Uncertain(SendCause::Connection(error)))
                | (false, SendError::Transient(SendCause::Connection(error))) => error,
                (_, error) => panic!("unexpected error: {error:?}; socket write tried: {tried}"),
            };
            assert_eq!(format!("{actual:?}"), cause);
        }
    }

    #[test]
    fn a_close_before_the_marker_is_transient() {
        let stop = Stop::new();
        let (closed, done) = mpsc::channel();
        let mut session = greeted(&stop, Policy::Interruptible, move |mut stream| {
            stream.conn.send_close_notify();
            stream.flush().unwrap();
            closed.send(()).unwrap();
        });
        done.recv_timeout(TIMEOUT).unwrap();
        let error = session.complete(TIMEOUT).unwrap_err();
        assert!(matches!(error, SendError::Transient(_)));
        assert_eq!(
            error.to_string(),
            "cannot SMTP end of DATA: closed by the server"
        );
    }

    /// Whether the peer saw input before its record was complete, and got the marker.
    type Observed = mpsc::Receiver<(bool, bool)>;

    /// A session with `lead` and the first `cut` bytes of one more TLS record waiting in its
    /// socket: `early`, or a key update without plaintext. Once told, the peer sends the
    /// rest, or never with `withhold`; it answers a marker with 250.
    fn split_record<'a>(
        stop: &'a Stop,
        policy: Policy,
        lead: &'static [u8],
        early: Option<&'static [u8]>,
        cut: usize,
        withhold: bool,
    ) -> (Session<'a>, mpsc::Sender<()>, Observed) {
        fn wire(conn: &mut ServerConnection) -> Vec<u8> {
            let mut bytes = Vec::new();
            while conn.wants_write() {
                conn.write_tls(&mut bytes).unwrap();
            }
            bytes
        }
        let (sent, queued) = mpsc::channel();
        let (go, told) = mpsc::channel();
        let (observed, observe) = mpsc::channel();
        let mut session = greeted(stop, policy, move |mut stream| {
            // Not before the client has read the greeting alone.
            told.recv().unwrap();
            stream.conn.writer().write_all(lead).unwrap();
            let mut bytes = wire(&mut stream.conn);
            match early {
                Some(reply) => stream.conn.writer().write_all(reply).unwrap(),
                None => stream.conn.refresh_traffic_keys().unwrap(),
            }
            let record = wire(&mut stream.conn);
            let (part, rest) = record.split_at(cut.min(record.len() - 1));
            bytes.extend_from_slice(part);
            stream.sock.write_all(&bytes).unwrap();
            sent.send(bytes.len()).unwrap();
            told.recv().unwrap();
            let mut hasty = false;
            if !withhold {
                let quiet = Duration::from_millis(200);
                stream.sock.set_read_timeout(Some(quiet)).unwrap();
                hasty = stream.sock.peek(&mut [0]).is_ok_and(|n| n > 0);
                stream.sock.write_all(rest).unwrap();
            }
            stream.sock.set_read_timeout(Some(10 * TIMEOUT)).unwrap();
            let mut marker = [0; 3];
            let finished = stream.read_exact(&mut marker).is_ok() && marker == *b".\r\n";
            if finished {
                stream.write_all(b"250 done\r\n").unwrap();
            }
            observed.send((hasty, finished)).unwrap();
        });
        session.timeout = 10 * TIMEOUT;
        session.start_budget(0);
        go.send(()).unwrap();
        let mut bytes = vec![0; queued.recv_timeout(TIMEOUT).unwrap()];
        let deadline = Instant::now() + TIMEOUT;
        while session.tx.stream.sock.peek(&mut bytes).unwrap() < bytes.len() {
            assert!(
                Instant::now() < deadline,
                "the partial record did not arrive"
            );
            thread::yield_now();
        }
        (session, go, observe)
    }

    /// Splits within the 5-byte TLS record header, right after it, and before the last byte.
    const CUTS: [usize; 5] = [1, 3, 4, 5, usize::MAX];

    fn assert_early_reply_is_refused(
        mut session: Session<'_>,
        complete: mpsc::Sender<()>,
        observed: Observed,
        cut: usize,
    ) {
        complete.send(()).unwrap();
        let result = session.complete(TIMEOUT);
        drop(session);
        assert_eq!(
            observed.recv_timeout(10 * TIMEOUT).unwrap(),
            (false, false),
            "the marker reached the peer, cut {cut}: {result:?}"
        );
        let error = result.unwrap_err();
        assert!(matches!(error, SendError::Transient(_)));
        assert_eq!(
            error.to_string(),
            "cannot SMTP end of DATA: unexpected server response"
        );
    }

    #[test]
    fn a_reply_partly_received_before_the_marker_is_refused() {
        for cut in CUTS {
            let stop = Stop::new();
            let (session, complete, observed) = split_record(
                &stop,
                Policy::Interruptible,
                b"",
                Some(b"250 early\r\n"),
                cut,
                false,
            );
            assert_early_reply_is_refused(session, complete, observed, cut);
        }
    }

    #[test]
    fn a_partial_reply_read_with_the_data_reply_is_refused() {
        for cut in CUTS {
            let stop = Stop::new();
            let (mut session, complete, observed) = split_record(
                &stop,
                Policy::Interruptible,
                b"354 go\r\n",
                Some(b"250 early\r\n"),
                cut,
                false,
            );
            session.expect(Stage::Data, |code| code == 354).unwrap();
            assert_early_reply_is_refused(session, complete, observed, cut);
        }
    }

    #[test]
    fn a_record_never_completed_times_out_before_the_marker() {
        for cut in [3, usize::MAX] {
            let stop = Stop::new();
            let (mut session, complete, observed) = split_record(
                &stop,
                Policy::Interruptible,
                b"",
                Some(b"250 early\r\n"),
                cut,
                true,
            );
            session.timeout = TIMEOUT;
            session.start_budget(0);
            complete.send(()).unwrap();
            let start = Instant::now();
            let result = session.complete(TIMEOUT);
            let elapsed = start.elapsed();
            drop(session);
            assert_eq!(
                observed.recv_timeout(10 * TIMEOUT).unwrap(),
                (false, false),
                "the marker reached the peer, cut {cut}: {result:?}"
            );
            let error = result.unwrap_err();
            assert!(matches!(error, SendError::Transient(_)));
            assert_eq!(error.to_string(), "cannot SMTP end of DATA: timed out");
            assert!(elapsed < 2 * TIMEOUT, "{elapsed:?}");
        }
    }

    #[test]
    fn a_blocking_policy_probe_does_not_wait_for_a_partial_record() {
        let stop = Stop::new();
        let (mut session, complete, observed) =
            split_record(&stop, Policy::Blocking, b"", None, 3, true);
        session.timeout = TIMEOUT;
        session.start_budget(0);
        complete.send(()).unwrap();
        let result = session.tx.fill("probe before an IMAP command", true);
        drop(session);
        assert_eq!(observed.recv_timeout(TIMEOUT).unwrap(), (false, false));
        assert!(!result.unwrap());
    }

    #[test]
    fn a_split_record_without_plaintext_does_not_stop_the_marker() {
        for cut in CUTS {
            let stop = Stop::new();
            let (mut session, complete, observed) =
                split_record(&stop, Policy::Interruptible, b"", None, cut, false);
            complete.send(()).unwrap();
            session.complete(TIMEOUT).unwrap();
            assert_eq!(
                observed.recv_timeout(10 * TIMEOUT).unwrap(),
                (false, true),
                "cut {cut}"
            );
        }
    }

    #[test]
    fn body_chunks_extend_the_same_budget_by_their_total_bytes() {
        let stop = Stop::new();
        let mut session = greeted(&stop, Policy::Interruptible, |mut stream| {
            stream.read_exact(&mut [0; 2048]).unwrap();
        });
        let start = Instant::now();
        session.tx.budget = Budget::new(start, TIMEOUT, 16 * 1024);
        session.body(&[b'x'; 1024]).unwrap();
        session.body(&[b'x'; 1024]).unwrap();
        assert_eq!(
            session.tx.budget.wait(start + TIMEOUT),
            Duration::from_millis(125)
        );
    }

    #[test]
    fn a_body_progressing_below_the_minimum_rate_ends_within_its_earned_time() {
        let stop = Stop::new();
        let reads = Arc::new(AtomicUsize::new(0));
        let progress = reads.clone();
        // At most 8 KiB/s, half the minimum rate; never silent for `TIMEOUT`.
        let mut session = greeted(&stop, Policy::Interruptible, move |mut stream| {
            while matches!(stream.sock.read(&mut [0; 1024]), Ok(1..)) {
                progress.fetch_add(1, Ordering::Relaxed);
                thread::sleep(Duration::from_millis(125));
            }
        });
        const BODY: u64 = 1024 * 1024;
        session.start_budget(BODY);
        let start = Instant::now();
        let mut sent = 0;
        let error = loop {
            assert!(sent < BODY, "the slow body was sent completely");
            match session.body(&[b'x'; 1024]) {
                Ok(()) => sent += 1024,
                Err(error) => break error,
            }
        };
        let elapsed = start.elapsed();
        assert!(
            reads.load(Ordering::Relaxed) >= 4,
            "peer didn't keep reading"
        );
        assert!(
            sent > 0 && elapsed >= TIMEOUT,
            "{sent} bytes in {elapsed:?}"
        );
        assert!(matches!(error, SendError::Transient(_)));
        assert_eq!(error.to_string(), "cannot SMTP message: timed out");
        let bound = TIMEOUT + Duration::from_secs_f64(sent as f64 / (16.0 * 1024.0));
        assert!(
            elapsed < bound + Duration::from_millis(500),
            "{sent} bytes took {elapsed:?}, allowed {bound:?}"
        );
    }
}
