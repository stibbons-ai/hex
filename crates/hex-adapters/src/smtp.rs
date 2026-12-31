//! Implicit TLS SMTP submission, one unchanged Document and one envelope recipient.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hex_application::forwarding::{SendCause, SendDisposition, SendDocument, SendError};
use hex_application::{ConnectionCause, Document, MailError};
use hex_domain::{DocumentId, OccurredAt};
use mail_parser::DateTime;
use rustls::ClientConfig;

use crate::config::ForwardingSettings;
use crate::control::euid;
use crate::mail_transport::{
    Budget, Secret, SetupError, Stop, Transport, client_config, connection, read_password,
};

const MAX_LINE: usize = 510; // RFC 5321 §4.5.3.1.5, excluding CRLF
const MAX_REPLY: usize = 16 * 1024;
const BOUNDARY: &str = "hex-document";
const END_DATA: &str = "SMTP end of DATA";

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
        )
        .map_err(transient)?;
        let mut session = Session {
            tx,
            timeout: settings.timeout,
        };
        session.tx.bound_writes = true;
        session.expect("SMTP greeting", |code| code == 220, false)?;
        session.command("SMTP EHLO", b"EHLO [127.0.0.1]\r\n", |code| code == 250)?;

        let mut plain = Vec::with_capacity(settings.user.len() + self.password.0.len() + 2);
        plain.push(0);
        plain.extend_from_slice(settings.user.as_bytes());
        plain.push(0);
        plain.extend_from_slice(self.password.0.as_bytes());
        let mut auth = String::from("AUTH PLAIN ");
        STANDARD.encode_string(plain, &mut auth);
        auth.push_str("\r\n");
        const AUTH: &str = "SMTP AUTH";
        if auth.len() <= MAX_LINE + 2 {
            session.command(AUTH, auth.as_bytes(), |code| code == 235)?;
        } else {
            // RFC 4954 §4: omit an initial response that would exceed the command limit.
            session.command(AUTH, b"AUTH PLAIN\r\n", |code| code == 334)?;
            session.command(AUTH, &auth.as_bytes()["AUTH PLAIN ".len()..], |code| {
                code == 235
            })?;
        }
        session.command(
            "SMTP MAIL FROM",
            format!("MAIL FROM:<{}>\r\n", self.settings.from.as_str()).as_bytes(),
            positive,
        )?;
        session.command(
            "SMTP RCPT TO",
            format!("RCPT TO:<{}>\r\n", self.settings.to.as_str()).as_bytes(),
            positive,
        )?;
        session.command("SMTP DATA", b"DATA\r\n", |code| code == 354)?;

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
        let name = match document.name.as_deref() {
            Some(name) => name,
            None => {
                default_name = format!("{id}.{}", mime.split_once('/').expect("media type").1);
                &default_name
            }
        };
        // Bound by the transfer's encoded bytes plus small fixed overhead and at most three
        // octets per name byte plus the continuation syntax. Time is earned only as sent.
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
        session.complete()?;
        session.tx.budget = Budget::new(Instant::now(), Duration::from_secs(1), 0);
        let _ = session
            .tx
            .send_bounded("SMTP QUIT", b"QUIT\r\n", &mut false);
        Ok(())
    }
}

fn filename<E>(name: &str, mut emit: impl FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
    if name.len() <= 60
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
        stage: &'static str,
        bytes: &[u8],
        accepted: impl FnOnce(u16) -> bool,
    ) -> Result<(), SendError> {
        self.start_budget(0);
        self.tx
            .send_bounded(stage, bytes, &mut false)
            .map_err(transient)?;
        self.expect(stage, accepted, false)
    }

    fn body(&mut self, bytes: &[u8]) -> Result<(), SendError> {
        self.tx
            .send_bounded("SMTP message", bytes, &mut false)
            .map_err(transient)?;
        self.tx.budget.advance(bytes.len());
        Ok(())
    }

    fn complete(&mut self) -> Result<(), SendError> {
        let mut started = false;
        self.tx
            .send_bounded(END_DATA, b".\r\n", &mut started)
            .map_err(|error| wire_error(error, started))?;
        self.start_budget(0);
        self.expect(END_DATA, positive, true)
    }

    fn expect(
        &mut self,
        stage: &'static str,
        accepted: impl FnOnce(u16) -> bool,
        final_reply: bool,
    ) -> Result<(), SendError> {
        let code = self
            .reply(stage)
            .map_err(|error| wire_error(error, final_reply))?;
        if accepted(code) {
            // We never pipeline. Buffered replies cannot belong to a command not yet sent.
            if !final_reply && !self.tx.buf.is_empty() {
                return Err(transient(connection(stage, ConnectionCause::Protocol)));
            }
            return Ok(());
        }
        let disposition = match code / 100 {
            4 => SendDisposition::Transient,
            5 if stage == "SMTP AUTH" => SendDisposition::Unauthorized,
            5 => SendDisposition::Rejected,
            _ if final_reply => SendDisposition::Uncertain,
            _ => SendDisposition::Transient,
        };
        Err(SendError {
            disposition,
            cause: SendCause::Reply { stage, code },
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
    SendError {
        disposition: if uncertain {
            SendDisposition::Uncertain
        } else {
            SendDisposition::Transient
        },
        cause: SendCause::Connection(error),
    }
}
