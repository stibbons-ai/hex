//! Real process walkthroughs and SMTP contracts using the same controlled TLS peer.

use std::os::fd::AsRawFd;

use hex_adapters::config;
use hex_adapters::intake::ForwardingState;
use hex_adapters::mail_transport::Stop;
use hex_adapters::smtp::Smtp;
use hex_application::forwarding::{ForwardingStore, SendCause, SendDocument, SendError};
use hex_application::{ConnectionCause, MailError, ReadEmail};
use hex_domain::{ForwardingFailure, ForwardingTarget};

use super::smtp_peer::{Action, PAPER_LOGIN, SEV_LOGIN, SmtpPeer, Stage, Submission};
use super::*;

const FROM: &str = "out@example.test";
const SEV: &str = "sevdesk@example.test";
const PAPER: &str = "paperless@example.test";
const SERVER_TEXT: &str = "SENTINEL-smtp-reply";
const NAME: &str = "SENTINEL-café.pdf";
const PDF: &[u8] = b"%PDF-1.7 SENTINEL-document-content\x00\xff";
/// What no log may show: names, bytes, server text and credentials, also as sent.
const PRIVATE: [&str; 9] = [
    "SENTINEL-caf",
    "%53%45%4E%54%49%4E%45%4C", // "SENTINEL" in an encoded file name
    "SENTINEL-document-content",
    "JVBERi0xLjcgU0VOVElORUwtZG9jdW1lbnQtY29udGVudAD/", // base64 of `PDF`
    SERVER_TEXT,
    SEV_LOGIN.1,
    PAPER_LOGIN.1,
    // base64 of NUL user NUL password
    "AHNldmRlc2stdXNlcgBTRU5USU5FTC1zZXZkZXNrLXBhc3M=",
    "AHBhcGVybGVzcy11c2VyAFNFTlRJTkVMLXBhcGVybGVzcy1wYXNz",
];

fn pdf(name: &str) -> Vec<u8> {
    let mut raw =
        format!("Message-ID: <{name}@example.test>\r\nContent-Type: application/pdf\r\n\r\n")
            .into_bytes();
    raw.extend_from_slice(PDF);
    raw
}

fn setup(home: &Home, peer: &Peer, targets: &str) {
    home.configure(
        peer,
        &format!("ca_file = '{}'\n{targets}", fixture("ca.pem").display()),
    );
}

fn target(home: &Home, name: &str, port: u16, to: &str, enabled: bool, timeout: u16) -> String {
    let (user, secret) = if name == "sevdesk" {
        SEV_LOGIN
    } else {
        PAPER_LOGIN
    };
    let password = if enabled {
        let path = home.path(&format!("{name}-password"));
        fs::write(&path, secret).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    } else {
        home.path("no-smtp-password")
    };
    format!(
        "[forwarding.{name}]\nenabled = {enabled}\nhost = '127.0.0.1'\nport = {port}\n\
        user = '{user}'\npassword_file = '{}'\nca_file = '{}'\nfrom = '{FROM}'\nto = '{to}'\ntimeout_secs = {timeout}\n",
        password.display(),
        fixture("ca.pem").display()
    )
}

fn both(home: &Home, sev: &SmtpPeer, paper: &SmtpPeer, enabled: bool) -> String {
    target(home, "sevdesk", sev.port, SEV, enabled, 10)
        + &target(home, "paperless-ngx", paper.port, PAPER, enabled, 10)
}

fn header<'a>(message: &'a Submission, name: &str) -> &'a str {
    std::str::from_utf8(&message.message)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .expect("expected header")
}

fn assert_envelope(message: &Submission, recipient: &str, target: &str) {
    assert_eq!(message.from, format!("MAIL FROM:<{FROM}>"));
    assert_eq!(message.to, format!("RCPT TO:<{recipient}>"));
    assert_eq!(header(message, "From: "), FROM);
    assert_eq!(header(message, "To: "), recipient);
    let id: DocumentId = header(message, "Subject: hex: Document ").parse().unwrap();
    assert_eq!(
        header(message, "Message-ID: "),
        format!("<{id}.{target}@hex.invalid>")
    );
    assert_eq!(
        message
            .message
            .windows(b"Content-Disposition: attachment".len())
            .filter(|&word| word == b"Content-Disposition: attachment")
            .count(),
        1
    );
}

fn attachment(message: &Submission) -> (String, String, Vec<u8>) {
    let parts = MimeEmail::default().parts(&message.message).unwrap();
    let mut parts = parts
        .into_iter()
        .filter(|part| part.declared_type != "text/plain");
    let part = parts.next().expect("decoded attachment");
    assert!(parts.next().is_none());
    (
        part.name.unwrap().into_owned(),
        part.declared_type.into_owned(),
        part.bytes.into_owned(),
    )
}

fn saved(
    home: &Home,
    imap: &Peer,
    target: ForwardingTarget,
    message: &Submission,
) -> (RunId, u8, ForwardingState) {
    let (store, _) = home.store(imap);
    let id = header(message, "Subject: hex: Document ").parse().unwrap();
    let (attempt, _, state) = store.forwarding_state(target, id).unwrap().unwrap();
    (attempt.run, attempt.count, state)
}

#[test]
fn each_document_gets_one_unchanged_email_per_target_across_repeat_and_restart() {
    let imap = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    let sev = SmtpPeer::start(|_, _| Action::Normal);
    let paper = SmtpPeer::start_as("server.pem", PAPER_LOGIN, |_, _| Action::Normal);
    let home = Home::new(&imap, "");
    setup(&home, &imap, &both(&home, &sev, &paper, true));
    let png = vec![b'x'; 10 * 1024 + 19];
    let mut raw = b"Message-ID: <several@example.test>\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
        --b\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"first.pdf\"\r\n\r\n".to_vec();
    raw.extend_from_slice(PDF);
    raw.extend_from_slice(b"\r\n--b\r\nContent-Type: image/png\r\nContent-Disposition: attachment; filename=\"scan.png\"\r\n\r\n");
    raw.extend_from_slice(&png);
    raw.extend_from_slice(b"\r\n--b\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename*=utf-8''SENTINEL-caf%C3%A9.pdf\r\n\r\nsecond PDF\r\n--b--\r\n");
    let log_path = home.path("forwarding.log");
    let running = home.spawn_logged(&log_path);
    imap.deliver(raw.clone(), vec!["\\Seen"]);
    let mut sample = None;
    for (peer, to, target) in [(&sev, SEV, "sevdesk"), (&paper, PAPER, "paperless-ngx")] {
        let mut actual = (0..3)
            .map(|_| {
                let message = peer.next();
                assert_envelope(&message, to, target);
                let decoded = attachment(&message);
                if decoded.0 == NAME && sample.is_none() {
                    sample = Some(message.message);
                }
                decoded
            })
            .collect::<Vec<_>>();
        actual.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            actual,
            [
                (
                    NAME.into(),
                    "application/pdf".into(),
                    b"second PDF".to_vec()
                ),
                ("first.pdf".into(), "application/pdf".into(), PDF.to_vec()),
                ("scan.png".into(), "image/png".into(), png.clone()),
            ]
        );
    }
    wait_for_log(&log_path, |log| {
        log.matches("SMTP handoff confirmed").count() == 6
    });
    let log = fs::read_to_string(&log_path).unwrap();
    home.assert_private_log(&log, &PRIVATE);
    println!(
        "Walkthrough log:\n{log}Captured SMTP DATA:\n{}",
        String::from_utf8(sample.unwrap()).unwrap()
    );
    running.stop();

    let running = home.spawn();
    imap.deliver(raw, vec![]);
    imap.wait_for("repeat moved after restart", |s| {
        s.folder(ACCEPTED).len() == 2
    });
    assert!(home.status().starts_with("status running"));
    assert!(
        sev.submissions
            .recv_timeout(Duration::from_millis(300))
            .is_err()
    );
    assert!(
        paper
            .submissions
            .recv_timeout(Duration::from_millis(300))
            .is_err()
    );
    let log = running.stop();
    assert!(log.contains("repeat delivery for Intake"));
    assert_eq!((sev.count(), paper.count()), (3, 3));
}

#[test]
fn a_stalled_target_does_not_stop_its_peer_mail_status_or_shutdown() {
    let imap = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    let sev = SmtpPeer::start(|_, stage| {
        if stage == Stage::End {
            Action::Hold
        } else {
            Action::Normal
        }
    });
    let paper = SmtpPeer::start_as("server.pem", PAPER_LOGIN, |_, _| Action::Normal);
    let home = Home::new(&imap, "");
    setup(&home, &imap, &both(&home, &sev, &paper, true));
    let log_path = home.path("forwarding.log");
    let running = home.spawn_logged(&log_path);
    imap.deliver(pdf("stalled"), vec![]);
    let unconfirmed = sev.next();
    let stalled = Instant::now();
    imap.deliver(pdf("while-stalled"), vec![]);
    imap.wait_for("both deliveries moved", |s| s.folder(ACCEPTED).len() == 2);
    for _ in 0..2 {
        assert_envelope(&paper.next(), PAPER, "paperless-ngx");
    }
    wait_for_log(&log_path, |log| {
        log.matches("SMTP handoff confirmed").count() == 2
    });
    assert!(home.status().starts_with("status running"));
    // The stalled target has a separate 10-minute confirmation wait.
    assert!(stalled.elapsed() < Duration::from_secs(8));
    let started = Instant::now();
    running.stop();
    assert!(started.elapsed() < Duration::from_secs(3));
    let (_, count, state) = saved(&home, &imap, ForwardingTarget::SevDesk, &unconfirmed);
    assert_eq!((count, state), (1, ForwardingState::Pending));
}

#[test]
fn transient_and_uncertain_end_of_data_are_retried_with_stable_identity() {
    let imap = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], pdf("again"))],
    );
    let sev = SmtpPeer::start(|i, at| {
        if i == 0 && at == Stage::End {
            Action::Reply("451 SENTINEL-smtp-reply\r\n")
        } else {
            Action::Normal
        }
    });
    let paper = SmtpPeer::start_as("server.pem", PAPER_LOGIN, |i, at| {
        if i == 0 && at == Stage::End {
            Action::Close
        } else {
            Action::Normal
        }
    });
    let home = Home::new(&imap, "");
    setup(&home, &imap, &both(&home, &sev, &paper, true));
    let log_path = home.path("forwarding.log");
    let running = home.spawn_logged(&log_path);
    let before = [sev.next(), paper.next()];
    wait_for_log(&log_path, |log| {
        let complete = log.rsplit_once('\n').map_or("", |(lines, _)| lines);
        complete.lines().any(|line| {
            line.contains("sevdesk") && line.contains("will retry") && line.ends_with("reply 451")
        }) && complete.lines().any(|line| {
            line.contains("paperless-ngx")
                && line.contains("will retry")
                && line.ends_with("(acceptance uncertain)")
        })
    });
    let after = [sev.next(), paper.next()];
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(
            header(before, "Message-ID: "),
            header(after, "Message-ID: ")
        );
        assert_eq!(attachment(before), attachment(after));
    }
    wait_for_log(&log_path, |log| {
        log.matches("SMTP handoff confirmed").count() == 2
    });
    running.stop();
    let log = fs::read_to_string(&log_path).unwrap();
    home.assert_private_log(&log, &PRIVATE);
    for (message, target) in after.iter().zip(ForwardingTarget::ALL) {
        let (_, count, state) = saved(&home, &imap, target, message);
        assert_eq!((count, state), (2, ForwardingState::Succeeded));
    }
}

#[test]
fn killed_after_end_of_data_counts_the_attempt_and_does_not_resend_its_sibling() {
    let imap = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], pdf("recorded")),
            message(2, vec![], pdf("unconfirmed")),
        ],
    );
    let sev = SmtpPeer::start(|i, at| {
        if i == 1 && at == Stage::End {
            Action::Hold
        } else {
            Action::Normal
        }
    });
    let home = Home::new(&imap, "");
    setup(
        &home,
        &imap,
        &target(&home, "sevdesk", sev.port, SEV, true, 10),
    );
    let log_path = home.path("forwarding.log");
    let running = home.spawn_logged(&log_path);
    let confirmed = sev.next();
    let unconfirmed = sev.next();
    running.kill();
    let (_, count, state) = saved(&home, &imap, ForwardingTarget::SevDesk, &confirmed);
    assert_eq!((count, state), (1, ForwardingState::Succeeded));
    let (first, count, state) = saved(&home, &imap, ForwardingTarget::SevDesk, &unconfirmed);
    assert_eq!((count, state), (1, ForwardingState::Pending));

    let running = home.spawn_logged(&log_path);
    let recovered = sev.next();
    assert_eq!(
        header(&unconfirmed, "Message-ID: "),
        header(&recovered, "Message-ID: ")
    );
    wait_for_log(&log_path, |log| log.contains("SMTP handoff confirmed"));
    running.stop();
    let (second, count, state) = saved(&home, &imap, ForwardingTarget::SevDesk, &recovered);
    assert_ne!(first, second);
    assert_eq!((count, state), (2, ForwardingState::Succeeded));
    assert_eq!(sev.count(), 3);
}

#[test]
fn rejection_fails_one_document_but_refused_credentials_pause_one_target() {
    let named_pdf = |id| {
        [
            b"Content-Disposition: attachment; filename*=utf-8''SENTINEL-caf%C3%A9.pdf\r\n"
                .as_slice(),
            &pdf(id),
        ]
        .concat()
    };
    let imap = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], named_pdf("rejected")),
            message(2, vec![], named_pdf("sibling")),
        ],
    );
    let sev = SmtpPeer::start(|i, at| {
        if i == 0 && at == Stage::End {
            Action::Reply("550 SENTINEL-smtp-reply\r\n")
        } else {
            Action::Normal
        }
    });
    let paper = SmtpPeer::start_as("server.pem", PAPER_LOGIN, |i, at| {
        if i == 0 && at == Stage::Auth {
            Action::Reply("535 SENTINEL-smtp-reply\r\n")
        } else {
            Action::Normal
        }
    });
    let home = Home::new(&imap, "");
    setup(&home, &imap, &both(&home, &sev, &paper, true));
    let log_path = home.path("forwarding.log");
    let running = home.spawn_logged(&log_path);
    let rejected = sev.next();
    let sibling = sev.next();
    wait_for_log(&log_path, |log| {
        log.contains("stopped until restart") && log.contains("SMTP handoff confirmed")
    });
    running.stop();
    let log = fs::read_to_string(&log_path).unwrap();
    home.assert_private_log(&log, &PRIVATE);
    assert_eq!(
        saved(&home, &imap, ForwardingTarget::SevDesk, &rejected).2,
        ForwardingState::Failed(ForwardingFailure::Rejected)
    );
    assert_eq!(
        saved(&home, &imap, ForwardingTarget::SevDesk, &sibling).2,
        ForwardingState::Succeeded
    );
    assert_eq!(
        saved(&home, &imap, ForwardingTarget::Paperless, &rejected).2,
        ForwardingState::Failed(ForwardingFailure::Unauthorized)
    );
    assert_eq!(paper.count(), 1);
    assert_eq!(attachment(&rejected).0, NAME);
    assert_eq!(attachment(&sibling).0, NAME);
    {
        use rusqlite::types::ValueRef::{Blob, Text};

        let db = rusqlite::Connection::open_with_flags(
            home.path("state").join(hex_adapters::intake::FILE),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut query = db.prepare("SELECT * FROM forwarding").unwrap();
        let columns = query.column_count();
        let mut rows = query.query([]).unwrap();
        let mut count = 0;
        while let Some(row) = rows.next().unwrap() {
            count += 1;
            for column in 0..columns {
                if let Text(bytes) | Blob(bytes) = row.get_ref(column).unwrap() {
                    for sentinel in PRIVATE {
                        assert!(
                            !bytes
                                .windows(sentinel.len())
                                .any(|part| part == sentinel.as_bytes()),
                            "private data in Forwarding column {column}"
                        );
                    }
                }
            }
        }
        assert_eq!(count, 3);
    }

    let running = home.spawn_logged(&log_path);
    let recovered = paper.next();
    assert_eq!(
        header(&sibling, "Subject: "),
        header(&recovered, "Subject: ")
    );
    wait_for_log(&log_path, |log| log.contains("SMTP handoff confirmed"));
    running.stop();
    assert_eq!(
        saved(&home, &imap, ForwardingTarget::Paperless, &recovered).2,
        ForwardingState::Succeeded
    );
    assert_eq!((sev.count(), paper.count()), (2, 2));
}

/// Store two due Documents with Forwarding disabled before starting the target.
fn two_waiting_documents() -> (Peer, Home, PathBuf) {
    let imap = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], pdf("earlier")),
            message(2, vec![], pdf("later")),
        ],
    );
    let home = Home::new(&imap, "");
    let log_path = home.path("forwarding.log");
    let running = home.spawn_logged(&log_path);
    wait_for_log(&log_path, |log| {
        log.matches("extracted 1 Document(s)").count() == 2
    });
    running.stop();
    (imap, home, log_path)
}

#[test]
fn a_restart_during_the_target_pause_delivers_the_backlog() {
    let (imap, home, log_path) = two_waiting_documents();
    let target_id = ForwardingTarget::SevDesk;
    let refused = SmtpPeer::start(|_, stage| match stage {
        Stage::Rcpt => Action::Reply("550 SENTINEL-smtp-reply\r\n"),
        _ => Action::Normal,
    });
    setup(
        &home,
        &imap,
        &target(&home, "sevdesk", refused.port, SEV, true, 1),
    );
    let running = home.spawn_logged(&log_path);
    wait_for_log(&log_path, |log| {
        log.contains("paused for 10 minutes: server refused the target")
    });
    running.stop();
    let log = fs::read_to_string(&log_path).unwrap();
    home.assert_private_log(&log, &PRIVATE);
    assert_eq!(log.matches("paused for 10 minutes").count(), 1);
    assert_eq!(refused.count(), 1);
    assert!(refused.submissions.try_recv().is_err());

    let (store, _) = home.store(&imap);
    let rows = store.pending_forwarding(target_id).unwrap();
    let [Ok(untouched), Ok(deferred)] = rows.as_slice() else {
        panic!("expected both Documents to stay pending: {rows:?}");
    };
    assert_eq!(untouched.attempt, None);
    assert_eq!(
        store
            .forwarding_state(target_id, untouched.document)
            .unwrap(),
        None
    );
    let (attempt, due, state) = store
        .forwarding_state(target_id, deferred.document)
        .unwrap()
        .unwrap();
    assert_eq!(
        (attempt.count, due, state),
        (1, deferred.due, ForwardingState::Pending)
    );
    assert!(due > untouched.due);
    drop(store);

    let accepting = SmtpPeer::start(|_, _| Action::Normal);
    setup(
        &home,
        &imap,
        &target(&home, "sevdesk", accepting.port, SEV, true, 1),
    );
    let running = home.spawn_logged(&log_path);
    let sent = [accepting.next(), accepting.next()];
    wait_for_log(&log_path, |log| {
        log.matches("SMTP handoff confirmed").count() == 2
    });
    running.stop();
    for (message, (id, attempts)) in sent
        .iter()
        .zip([(untouched.document, 1), (deferred.document, 2)])
    {
        assert_envelope(message, SEV, "sevdesk");
        assert_eq!(header(message, "Subject: hex: Document "), id.to_string());
        let (_, count, state) = saved(&home, &imap, target_id, message);
        assert_eq!((count, state), (attempts, ForwardingState::Succeeded));
    }
}

#[test]
fn unreadable_forwarding_row_logs_its_document_id_and_does_not_block_its_sibling() {
    let valid_run = RunId::generate().to_bytes();
    let v4_run = 0x550e8400e29b41d4a716446655440000_u128.to_be_bytes();
    for (run, state, cause, field, refusal) in [
        (*b"SENTINEL-row-val", "pending", None, "run", None),
        (valid_run, "SENTINEL-row-state", None, "state", None),
        (valid_run, "pending", Some("rejected"), "state", None),
        (v4_run, "succeeded", None, "run", None),
        (v4_run, "failed", Some("expired"), "run", None),
        (v4_run, "pending", None, "run", Some(Stage::Auth)),
        (v4_run, "pending", None, "run", Some(Stage::Rcpt)),
    ] {
        let (imap, home, log_path) = two_waiting_documents();
        let (store, _) = home.store(&imap);
        let rows = store.pending_forwarding(ForwardingTarget::SevDesk).unwrap();
        let [Ok(first), Ok(second)] = rows.as_slice() else {
            panic!("expected two pending Documents: {rows:?}");
        };
        let (corrupt, healthy, due) = if refusal.is_some() {
            (second, first, i64::MAX)
        } else {
            (first, second, 0)
        };
        drop(store);
        let db_path = home.path("state").join(hex_adapters::intake::FILE);
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        db.execute(
            "INSERT INTO forwarding (document, target, run, attempts, due_at, state, cause)
             VALUES (?1, 'sevdesk', ?2, 1, ?3, ?4, ?5)",
            (corrupt.document.to_bytes(), run, due, state, cause),
        )
        .unwrap();
        drop(db);

        let peer = SmtpPeer::start(move |_, stage| match (refusal, stage) {
            (Some(Stage::Auth), Stage::Auth) => Action::Reply("535 SENTINEL-smtp-reply\r\n"),
            (Some(Stage::Rcpt), Stage::Rcpt) => Action::Reply("550 SENTINEL-smtp-reply\r\n"),
            _ => Action::Normal,
        });
        setup(
            &home,
            &imap,
            &target(&home, "sevdesk", peer.port, SEV, true, 1),
        );
        let running = home.spawn_logged(&log_path);
        let outcome = match refusal {
            Some(Stage::Auth) => "stopped until restart: credentials refused",
            Some(Stage::Rcpt) => "paused for 10 minutes: server refused the target",
            _ => {
                let sent = peer.next();
                assert_eq!(
                    header(&sent, "Subject: hex: Document "),
                    healthy.document.to_string()
                );
                "SMTP handoff confirmed"
            }
        };
        wait_for_log(&log_path, |log| log.contains(outcome));
        running.stop();
        let log = fs::read_to_string(&log_path).unwrap();
        let diagnostic = format!(
            "cannot read pending Document {}: stored Forwarding {field} is invalid",
            corrupt.document
        );
        assert!(
            log.find(&diagnostic)
                .is_some_and(|at| at < log.find(outcome).unwrap()),
            "{refusal:?}: {log}"
        );
        home.assert_private_log(&log, &PRIVATE);
        assert!(!log.contains("SENTINEL-row"));
        assert_eq!(peer.count(), 1);

        let db = rusqlite::Connection::open(db_path).unwrap();
        let unchanged: bool = db
            .query_row(
                "SELECT run = ?2 AND attempts = 1 AND due_at = ?3 AND state = ?4 AND cause IS ?5
                 FROM forwarding WHERE document = ?1 AND target = 'sevdesk'",
                (corrupt.document.to_bytes(), run, due, state, cause),
                |row| row.get(0),
            )
            .unwrap();
        assert!(unchanged, "malformed Forwarding row changed");
    }
}

const DISABLED_HOST: &str = "disabled.invalid";
const ENABLED_HOST: &str = "localhost";
const TRACE_LOADED: &str = "(forwarding trace loaded)\n";

struct ForwardingTrace {
    library: PathBuf,
    log: PathBuf,
}

impl ForwardingTrace {
    fn new(home: &Home) -> Self {
        let library = home.path("forwarding-trace.so");
        let log = home.path("forwarding-trace.log");
        let link = if cfg!(target_os = "macos") {
            "-dynamiclib"
        } else {
            "-shared"
        };
        let mut cc = Command::new("cc");
        cc.args([link, "-fPIC", "-Wall", "-Wextra", "-Werror"])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/forwarding_trace.c"))
            .arg("-o")
            .arg(&library);
        if cfg!(target_os = "linux") {
            cc.arg("-ldl");
        }
        let output = cc.output().unwrap();
        assert!(
            output.status.success(),
            "compiling Forwarding observer: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Self { library, log }
    }

    fn spawn(&self, home: &Home, server_log: &Path) -> Running {
        let preload = if cfg!(target_os = "macos") {
            "DYLD_INSERT_LIBRARIES"
        } else {
            "LD_PRELOAD"
        };
        fs::write(&self.log, []).unwrap();
        Running(Some(
            home.command()
                .env(preload, &self.library)
                .env("HEX_TEST_FORWARDING_TRACE", &self.log)
                .stderr(fs::File::create(server_log).unwrap())
                .spawn()
                .unwrap(),
        ))
    }

    fn assert_enabled_only(&self, home: &Home) {
        let trace = fs::read_to_string(&self.log).unwrap();
        assert!(
            trace.starts_with(TRACE_LOADED),
            "Forwarding observer did not load: {trace:?}"
        );
        assert!(
            !trace.lines().any(|name| name == DISABLED_HOST),
            "resolved disabled host: {trace:?}"
        );
        assert!(
            trace.lines().any(|name| name == ENABLED_HOST),
            "resolver observer missed enabled host: {trace:?}"
        );
        let opens = |name| {
            let path = home.path(name);
            trace
                .lines()
                .filter_map(|line| line.strip_prefix("open "))
                .filter(|opened| Path::new(opened) == path)
                .count()
        };
        assert_eq!(
            opens("sevdesk-password"),
            1,
            "expected one enabled password open: {trace:?}"
        );
        assert_eq!(
            opens("paperless-ngx-password"),
            0,
            "opened disabled password: {trace:?}"
        );
    }
}

#[test]
fn forwarding_absent_or_disabled_never_connects_and_enabling_drains_the_backlog() {
    let imap = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], pdf("backlog"))],
    );
    let sev = SmtpPeer::start(|_, _| Action::Normal);
    let paper = SmtpPeer::start_as("server.pem", PAPER_LOGIN, |_, _| Action::Normal);
    let home = Home::new(&imap, "");
    let log_path = home.path("forwarding.log");
    let trace = ForwardingTrace::new(&home);
    let off = both(&home, &sev, &paper, false).replace("127.0.0.1", DISABLED_HOST);
    for (i, settings) in [String::new(), off].into_iter().enumerate() {
        setup(&home, &imap, &settings);
        let running = trace.spawn(&home, &log_path);
        if i == 1 {
            imap.deliver(pdf("still-disabled"), vec![]);
        }
        wait_for_log(&log_path, |log| log.contains("extracted 1 Document(s)"));
        assert!(home.status().starts_with("status running"));
        running.stop();
        let observed = fs::read_to_string(&trace.log).unwrap();
        assert_eq!(
            observed, TRACE_LOADED,
            "expected observer load only, got: {observed:?}"
        );
        let log = fs::read_to_string(&log_path).unwrap();
        assert!(
            !log.contains("password_file"),
            "disabled target opened files: {log}"
        );
        let (store, _) = home.store(&imap);
        for (event, _) in store.document_handoffs().unwrap() {
            for target in ForwardingTarget::ALL {
                assert_eq!(
                    store.forwarding_state(target, event.document).unwrap(),
                    None
                );
            }
        }
        assert_eq!((sev.count(), paper.count()), (0, 0));
    }
    // An enabled target with misconfigured credentials must not stop the other worker.
    let unavailable = target(&home, "paperless-ngx", paper.port, PAPER, false, 10)
        .replace("enabled = false", "enabled = true");
    setup(
        &home,
        &imap,
        &(target(&home, "sevdesk", sev.port, SEV, true, 10).replace("127.0.0.1", ENABLED_HOST)
            + &unavailable),
    );
    let running = trace.spawn(&home, &log_path);
    let mut sent = [0; 2].map(|_| {
        let message = sev.next();
        assert_envelope(&message, SEV, "sevdesk");
        header(&message, "Subject: hex: Document ")
            .parse::<DocumentId>()
            .unwrap()
    });
    wait_for_log(&log_path, |log| {
        log.matches("SMTP handoff confirmed").count() == 2
            && log.lines().any(|line| {
                line.contains("Forwarding paperless-ngx unavailable until restart:")
                    && line.contains("cannot read `password_file`")
            })
    });
    running.stop();
    trace.assert_enabled_only(&home);
    let (store, _) = home.store(&imap);
    let mut waiting = store
        .pending_forwarding(ForwardingTarget::Paperless)
        .unwrap()
        .into_iter()
        .map(|row| {
            let row = row.unwrap();
            assert_eq!(row.attempt, None);
            row.document
        })
        .collect::<Vec<_>>();
    waiting.sort_unstable_by_key(|id| id.to_bytes());
    sent.sort_unstable_by_key(|id| id.to_bytes());
    assert_eq!(waiting, sent);
    assert_eq!((sev.count(), paper.count()), (2, 0));
}

#[test]
fn a_disabled_target_with_valid_credentials_stays_off_beside_an_enabled_one() {
    let imap = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], pdf("one-target"))],
    );
    let sev = SmtpPeer::start(|_, _| Action::Normal);
    let paper = SmtpPeer::start_as("server.pem", PAPER_LOGIN, |_, _| Action::Normal);
    let home = Home::new(&imap, "");
    let off = target(&home, "paperless-ngx", paper.port, PAPER, true, 10)
        .replace("enabled = true", "enabled = false")
        .replace("127.0.0.1", DISABLED_HOST);
    setup(
        &home,
        &imap,
        &(target(&home, "sevdesk", sev.port, SEV, true, 10).replace("127.0.0.1", ENABLED_HOST)
            + &off),
    );
    let log_path = home.path("forwarding.log");
    let trace = ForwardingTrace::new(&home);
    let running = trace.spawn(&home, &log_path);
    let sent = sev.next();
    wait_for_log(&log_path, |log| log.contains("SMTP handoff confirmed"));
    running.stop();
    trace.assert_enabled_only(&home);
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("Forwarding paperless-ngx off"), "{log}");
    assert_eq!((sev.count(), paper.count()), (1, 0));
    let id: DocumentId = header(&sent, "Subject: hex: Document ").parse().unwrap();
    let (store, _) = home.store(&imap);
    let waiting = |target| {
        let rows = store.pending_forwarding(target).unwrap();
        rows.into_iter()
            .map(|row| row.unwrap().document)
            .collect::<Vec<_>>()
    };
    assert_eq!(waiting(ForwardingTarget::SevDesk), []);
    assert_eq!(waiting(ForwardingTarget::Paperless), [id]);
}

#[test]
fn enabling_a_target_fails_the_expired_backlog_and_sends_the_rest() {
    expired_backlog(false);
}

#[test]
fn enabling_a_target_fails_the_expired_backlog_even_if_cleanup_fails() {
    expired_backlog(true);
}

fn expired_backlog(refuse_cleanup: bool) {
    const DAY: u64 = 86_400_000;
    let imap = Peer::start("IMAP4rev1 MOVE IDLE", vec![]);
    let sev = SmtpPeer::start(|_, _| Action::Normal);
    let home = Home::new(&imap, "");
    setup(
        &home,
        &imap,
        &target(&home, "sevdesk", sev.port, SEV, true, 10),
    );
    let config = home.path("hex.toml");
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("document_retention_days = 3\n{settings}")).unwrap();
    // What earlier runs without the target left behind.
    let (intakes, source) = home.store(&imap);
    let documents = SqliteDocumentStore::open(&home.path("state")).unwrap();
    let now = SystemClock.now().unix_millis();
    let [old, young] = [(1, "old", 4), (2, "young", 2)].map(|(uid, name, days)| {
        let at = OccurredAt::from_unix_millis(now - days * DAY);
        let (intake, run) = seed_intake(&intakes, &source, uid, at, &pdf(name));
        let document = DocumentId::derive(intake, PartPosition::new(0));
        let stored = Document {
            kind: DocumentType::Pdf,
            name: None,
            bytes: PDF.into(),
        };
        documents.put(document, &stored, at).unwrap();
        intakes
            .hand_off(&DocumentReceived {
                id: EventId::generate(),
                document,
                intake,
                at,
            })
            .unwrap();
        intakes.record_extracted(intake, run).unwrap();
        document
    });
    drop((documents, intakes));
    if refuse_cleanup {
        rusqlite::Connection::open(home.path("state").join(documents::FILE))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE DELETE ON documents
                 BEGIN SELECT RAISE(ABORT, 'failed purge'); END;",
            )
            .unwrap();
    }

    let log_path = home.path("forwarding.log");
    let running = home.spawn_logged(&log_path);
    if refuse_cleanup {
        wait_for_log(&log_path, |log| {
            log.contains("cannot clean up expired Documents")
        });
    }
    let sent = sev.next();
    assert_eq!(
        header(&sent, "Subject: hex: Document "),
        young.to_string(),
        "an expired Document was sent"
    );
    wait_for_log(&log_path, |log| log.contains("SMTP handoff confirmed"));
    running.stop();
    if refuse_cleanup {
        let documents = SqliteDocumentStore::open(&home.path("state")).unwrap();
        assert_eq!(
            documents.get(old).unwrap().unwrap().document.bytes.as_ref(),
            PDF
        );
    }
    let (store, _) = home.store(&imap);
    let state = |id| {
        store
            .forwarding_state(ForwardingTarget::SevDesk, id)
            .unwrap()
            .unwrap()
            .2
    };
    assert_eq!(
        (state(old), state(young)),
        (
            ForwardingState::Failed(ForwardingFailure::Expired),
            ForwardingState::Succeeded
        )
    );
    assert_eq!(sev.count(), 1);
}

fn direct(
    port: u16,
    timeout: u16,
    ca: &str,
    name: Option<&str>,
    bytes: &[u8],
    stop: &Stop,
) -> Result<(), SendError> {
    let (_home, settings) = direct_settings(port, timeout, ca);
    send_direct(
        &Smtp::new(&settings.forwarding[0], stop).unwrap(),
        name,
        bytes,
    )
}

fn send_direct(sender: &Smtp<'_>, name: Option<&str>, bytes: &[u8]) -> Result<(), SendError> {
    sender.send(
        document_id(),
        &Document {
            kind: DocumentType::Pdf,
            name: name.map(Into::into),
            bytes: bytes.into(),
        },
        OccurredAt::from_unix_millis(0),
    )
}

/// `ca` empty: no `ca_file`, so the system's roots.
fn direct_settings(port: u16, timeout: u16, ca: &str) -> (Home, config::Settings) {
    let home = Home::isolated();
    let target = target(&home, "sevdesk", port, SEV, true, timeout);
    let ca_file = |name| format!("ca_file = '{}'\n", fixture(name).display());
    let chosen = if ca.is_empty() {
        String::new()
    } else {
        ca_file(ca)
    };
    let target = target.replace(&ca_file("ca.pem"), &chosen);
    let settings = config::parse(&format!(
        "socket = '/tmp/hex.sock'
state = '/tmp/hex'
[mailbox]
host = 'localhost'
user = 'imap'
password_file = '/unused'
category = 'ER'
{target}"
    ))
    .unwrap();
    (home, settings)
}

fn document_id() -> DocumentId {
    "doc_550e8400-e29b-51d4-a716-446655440000".parse().unwrap()
}

#[test]
fn smtp_small_message_literal_and_filenames_round_trip_without_injection() {
    let peer = SmtpPeer::start(|_, _| Action::Normal);
    direct(
        peer.port,
        1,
        "ca.pem",
        Some("tiny.pdf"),
        b"a\x00\xff",
        &Stop::new(),
    )
    .unwrap();
    let message = peer.next();
    assert_envelope(&message, SEV, "sevdesk");
    assert_eq!(message.message, b"From: out@example.test\r\nTo: sevdesk@example.test\r\n\
        Subject: hex: Document doc_550e8400-e29b-51d4-a716-446655440000\r\n\
        Date: Thu, 1 Jan 1970 00:00:00 +0000\r\n\
        Message-ID: <doc_550e8400-e29b-51d4-a716-446655440000.sevdesk@hex.invalid>\r\n\
        MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"hex-document\"\r\n\r\n\
        --hex-document\r\nContent-Type: text/plain; charset=us-ascii\r\n\r\nForwarded by hex.\r\n\
        --hex-document\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\
        Content-Disposition: attachment;\r\n filename=\"tiny.pdf\"\r\n\r\nYQD/\r\n--hex-document--\r\n");
    let long = format!("{}-café-\r\n\".pdf", "😀".repeat(350));
    let long_ascii = format!("{}.pdf", "a".repeat(1024));
    for name in [
        Some("bill\r\nBcc: extra@example.test.pdf"),
        Some("x\r\nBcc: extra@example.test\\\".pdf"),
        Some(r#"x"; filename="other.pdf"#),
        Some(r"a\b.pdf"),
        Some("café.pdf"),
        Some("=?utf-8?B?Zm9v?=.pdf"),
        Some(long.as_str()),
        Some(long_ascii.as_str()),
        None,
        Some(""),
    ] {
        direct(peer.port, 1, "ca.pem", name, PDF, &Stop::new()).unwrap();
        let message = peer.next();
        assert_envelope(&message, SEV, "sevdesk");
        for line in message.message.split(|&byte| byte == b'\n') {
            let len = line.strip_suffix(b"\r").unwrap_or(line).len();
            assert!(len <= 998, "SMTP message line has {len} bytes, max 998");
        }
        assert!(!message.message.windows(5).any(|line| line == b"\nBcc:"));
        let expected = match name {
            None | Some("") => "doc_550e8400-e29b-51d4-a716-446655440000.pdf".into(),
            Some(name) => name.to_owned(),
        };
        assert_eq!(
            attachment(&message),
            (expected, "application/pdf".into(), PDF.to_vec())
        );
        if !matches!(name, None | Some("")) {
            let raw = std::str::from_utf8(&message.message).unwrap();
            assert!(raw.contains("\r\n filename*0*="), "{name:?}");
            assert!(!raw.contains("filename="), "{name:?}");
        }
    }
}

const AUTH_REFUSALS: [(&str, u16, bool); 7] = [
    ("530 SENTINEL-smtp-reply\r\n", 530, true),
    ("534 SENTINEL-smtp-reply\r\n", 534, true),
    ("535 SENTINEL-smtp-reply\r\n", 535, true),
    ("538 SENTINEL-smtp-reply\r\n", 538, true),
    ("500 SENTINEL-smtp-reply\r\n", 500, false),
    ("504 SENTINEL-smtp-reply\r\n", 504, false),
    ("554 SENTINEL-smtp-reply\r\n", 554, false),
];

#[test]
fn smtp_accepts_confirmation_after_the_command_timeout() {
    let peer = SmtpPeer::start(|_, stage| {
        if stage == Stage::End {
            // The marker has arrived; the peer processes DATA for longer than a command gets.
            sleep(Duration::from_millis(1_250));
        }
        Action::Normal
    });
    let (_home, mut settings) = direct_settings(peer.port, 1, "ca.pem");
    settings.forwarding[0].final_reply_timeout = Duration::from_secs(5);
    send_direct(
        &Smtp::new(&settings.forwarding[0], &Stop::new()).unwrap(),
        None,
        PDF,
    )
    .unwrap();
    assert_envelope(&peer.next(), SEV, "sevdesk");
}

#[test]
fn smtp_auth_challenges_when_the_initial_response_would_exceed_the_line_limit() {
    use std::mem::discriminant;

    let password = std::str::from_utf8(&[b'x'; 1024]).unwrap();
    let transient = Some(discriminant(&SendError::Transient(SendCause::Reply {
        stage: "SMTP AUTH",
        code: 454,
    })));
    let unauthorized = discriminant(&SendError::Unauthorized {
        stage: "SMTP AUTH",
        code: 535,
    });
    let target_refused = discriminant(&SendError::TargetRefused {
        stage: "SMTP AUTH",
        code: 504,
    });
    for (stage, action, expected) in [
        (Stage::Password, Action::Normal, None),
        (
            Stage::Auth,
            Action::ReplyAndExpectClose("235 accepted\r\n"),
            transient,
        ),
        (Stage::Password, Action::Reply("454 later\r\n"), transient),
        (
            Stage::Password,
            Action::Reply("23x malformed\r\n"),
            transient,
        ),
        (Stage::Password, Action::Close, transient),
        (Stage::Password, Action::Hold, transient),
    ]
    .into_iter()
    .chain(
        [Stage::Auth, Stage::Password]
            .into_iter()
            .flat_map(|stage| {
                AUTH_REFUSALS.map(|(reply, _, credentials)| {
                    (
                        stage,
                        Action::Reply(reply),
                        Some(if credentials {
                            unauthorized
                        } else {
                            target_refused
                        }),
                    )
                })
            }),
    ) {
        let peer = SmtpPeer::start_as("server.pem", (SEV_LOGIN.0, password), move |_, at| {
            if at == stage { action } else { Action::Normal }
        });
        let (home, settings) = direct_settings(peer.port, 1, "ca.pem");
        fs::write(home.path("sevdesk-password"), password).unwrap();
        let result = send_direct(
            &Smtp::new(&settings.forwarding[0], &Stop::new()).unwrap(),
            None,
            PDF,
        );
        peer.reached(stage);
        assert_eq!(
            result.as_ref().err().map(discriminant),
            expected,
            "{result:?}"
        );
        if expected.is_none() {
            assert_envelope(&peer.next(), SEV, "sevdesk");
        }
    }
}

#[test]
fn smtp_refused_connection_is_transient() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // The client owns an ephemeral local port but does not listen on it.
    let connected = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let port = connected.local_addr().unwrap().port();
    let error = direct(port, 1, "ca.pem", None, PDF, &Stop::new()).unwrap_err();
    assert!(
        matches!(
            error,
            SendError::Transient(SendCause::Connection(MailError::Connection {
                during: "connect",
                cause: ConnectionCause::Io(io::ErrorKind::ConnectionRefused),
            }))
        ),
        "{error:?}"
    );
}

#[test]
fn smtp_rejects_an_extra_reply_before_the_end_of_data() {
    let peer = SmtpPeer::start(|_, stage| match stage {
        Stage::Data => Action::Reply("354 continue\r\n250 premature\r\n"),
        _ => Action::Normal,
    });
    let error = direct(peer.port, 1, "ca.pem", None, PDF, &Stop::new()).unwrap_err();
    assert!(matches!(
        error,
        SendError::Transient(SendCause::Connection(MailError::Connection {
            during: "SMTP DATA",
            cause: ConnectionCause::Protocol,
        }))
    ));
}

#[test]
fn smtp_does_not_finish_data_with_unsolicited_input() {
    let peer = SmtpPeer::start(|_, stage| match stage {
        Stage::Body => Action::DuringBody("250 premature\r\n"),
        Stage::End => Action::Reply("550 rejected\r\n"),
        _ => Action::Normal,
    });
    let bytes = vec![b'x'; 4 * 1024 * 1024];
    let error = direct(peer.port, 2, "ca.pem", None, &bytes, &Stop::new()).unwrap_err();
    assert!(
        matches!(
            error,
            SendError::Transient(SendCause::Connection(MailError::Connection {
                during: "SMTP end of DATA",
                cause: ConnectionCause::Protocol,
            }))
        ),
        "{error:?}"
    );
    peer.reached(Stage::Closed);
    assert!(
        peer.submissions.try_recv().is_err(),
        "peer received the DATA marker"
    );
}

#[test]
fn smtp_stopped_before_send_does_not_connect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Stop::new();
    stop.trigger();
    let error = direct(port, 1, "ca.pem", None, PDF, &stop).unwrap_err();
    assert!(
        matches!(
            error,
            SendError::Transient(SendCause::Connection(MailError::Stopped))
        ),
        "{error:?}"
    );
    // An erroneously spawned connector can outlive the returning send.
    sleep(Duration::from_millis(100));
    let accepted = listener.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == io::ErrorKind::WouldBlock),
        "stopped send reached listener: {accepted:?}"
    );
}

#[test]
fn smtp_stop_interrupts_a_pending_loopback_connect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // Reduce the accept queue; keep it full without ever accepting.
    // SAFETY: the live listener owns this TCP descriptor.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
    let addr = listener.local_addr().unwrap();
    let mut queued = Vec::new();
    for _ in 0..32 {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
            Ok(socket) => queued.push(socket),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => break,
            Err(error) => panic!("filling loopback backlog: {error}"),
        }
    }
    assert!(queued.len() < 32, "loopback accept queue did not fill");
    let (home, settings) = direct_settings(addr.port(), 3, "ca.pem");
    let stop = Stop::new();
    let smtp = Smtp::new(&settings.forwarding[0], &stop).unwrap();
    thread::scope(|scope| {
        let (sent, result) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let _ = sent.send(send_direct(&smtp, None, PDF));
        });
        assert!(
            matches!(
                result.recv_timeout(Duration::from_millis(150)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "connection was not pending"
        );
        stop.trigger();
        let error = result
            .recv_timeout(Duration::from_secs(1))
            .expect("Stop did not interrupt the pending connect")
            .unwrap_err();
        assert!(matches!(
            error,
            SendError::Transient(SendCause::Connection(MailError::Stopped))
        ));
    });
    drop(home);
}

#[test]
fn smtp_classifies_scripted_faults_at_every_reply_stage() {
    use std::mem::discriminant;

    use SendError::{Rejected, TargetRefused, Transient, Unauthorized, Uncertain};
    let long_line: &str = format!("250 {}\r\n", "x".repeat(507)).leak();
    let unterminated: &str = format!("250 {}", "x".repeat(507)).leak();
    let long_reply: &str =
        (format!("250-{}\r\n", "x".repeat(500)).repeat(33) + "250 end\r\n").leak();
    let protocol = "unexpected server response";
    thread::scope(|scope| {
        for (stage, name, unexpected) in [
            (Stage::Greeting, "SMTP greeting", 250),
            (Stage::Ehlo, "SMTP EHLO", 220),
            (Stage::Auth, "SMTP AUTH", 250),
            (Stage::Mail, "SMTP MAIL FROM", 354),
            (Stage::Rcpt, "SMTP RCPT TO", 354),
            (Stage::Data, "SMTP DATA", 250),
            (Stage::End, "SMTP end of DATA", 354),
        ] {
            scope.spawn(move || {
                let last = stage == Stage::End;
                let transient = discriminant(&Transient(SendCause::Reply {
                    stage: name,
                    code: 451,
                }));
                let uncertain = discriminant(&Uncertain(SendCause::Reply {
                    stage: name,
                    code: unexpected,
                }));
                let lost = if last { uncertain } else { transient };
                let unauthorized = discriminant(&Unauthorized {
                    stage: name,
                    code: 535,
                });
                let refused = discriminant(&TargetRefused {
                    stage: name,
                    code: 550,
                });
                let rejected = discriminant(&Rejected {
                    stage: name,
                    code: 550,
                });
                let reply = |code: u16| format!("{name}: reply {code}");
                let failed = |cause| format!("cannot {name}: {cause}");
                let wrong_class: &str = format!("{unexpected} SENTINEL-smtp-reply\r\n").leak();
                for (action, disposition, cause) in [
                    (
                        Action::Reply("451 SENTINEL-smtp-reply\r\n"),
                        transient,
                        reply(451),
                    ),
                    (
                        Action::Reply("550 SENTINEL-smtp-reply\r\n"),
                        if last { rejected } else { refused },
                        reply(550),
                    ),
                    (Action::Reply(wrong_class), lost, reply(unexpected)),
                    (Action::Close, lost, failed("closed by the server")),
                    (Action::Hold, lost, failed("timed out")),
                    (
                        Action::Reply("250-SENTINEL-smtp-reply\r\n251 wrong continuation\r\n"),
                        lost,
                        failed(protocol),
                    ),
                    (Action::Reply(long_line), lost, failed(protocol)),
                    (Action::Reply(unterminated), lost, failed(protocol)),
                    (Action::Reply(long_reply), lost, failed(protocol)),
                    (Action::Reply("2x0 digits\r\n"), lost, failed(protocol)),
                    (Action::Reply("260 digit class\r\n"), lost, failed(protocol)),
                    (Action::Reply("25x digits\r\n"), lost, failed(protocol)),
                    (Action::Reply("25\r\n"), lost, failed(protocol)),
                    (Action::Reply("650 class\r\n"), lost, failed(protocol)),
                    (Action::Reply("250_separator\r\n"), lost, failed(protocol)),
                    (Action::Reply("250 bare\nLF\r\n"), lost, failed(protocol)),
                    (Action::Reply("250 bad\0text\r\n"), lost, failed(protocol)),
                    (
                        Action::Reply("250-bad\0text\r\n250 OK\r\n"),
                        lost,
                        failed(protocol),
                    ),
                ]
                .into_iter()
                .chain(AUTH_REFUSALS.into_iter().map(|(line, code, credentials)| {
                    let disposition = if last {
                        rejected
                    } else if stage == Stage::Auth && credentials {
                        unauthorized
                    } else {
                        refused
                    };
                    (Action::Reply(line), disposition, reply(code))
                })) {
                    let peer = SmtpPeer::start(
                        move |_, at| if at == stage { action } else { Action::Normal },
                    );
                    let (_home, mut settings) = direct_settings(peer.port, 1, "ca.pem");
                    settings.forwarding[0].final_reply_timeout = Duration::from_secs(1);
                    let stop = Stop::new();
                    let sender = Smtp::new(&settings.forwarding[0], &stop).unwrap();
                    let error = send_direct(&sender, None, PDF).unwrap_err();
                    let suffix = if disposition == uncertain {
                        " (acceptance uncertain)"
                    } else {
                        ""
                    };
                    assert_eq!(
                        (discriminant(&error), error.to_string()),
                        (disposition, cause + suffix)
                    );
                    assert!(!format!("{error:?}").contains(SERVER_TEXT));
                }
            });
        }
    });
}

#[test]
fn smtp_accepts_any_positive_final_reply_whatever_quit_gets() {
    for (stage, action) in [
        (Stage::End, Action::Reply("250\r\n")),
        (Stage::End, Action::Reply("251 queued elsewhere\r\n")),
        (Stage::Quit, Action::Reply("502 refused\r\n")),
        (Stage::Quit, Action::Close),
    ] {
        let peer = SmtpPeer::start(move |_, at| if at == stage { action } else { Action::Normal });
        direct(peer.port, 1, "ca.pem", None, PDF, &Stop::new()).unwrap();
        peer.reached(stage);
    }
}

#[test]
fn smtp_refuses_unusable_password_and_ca_files_promptly() {
    use std::os::unix::ffi::OsStrExt;

    fn replace_with_fifo(path: &Path) {
        fs::remove_file(path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    type Spoil = fn(&Path, &Path);
    let cases: [(&str, Spoil); 10] = [
        ("PasswordFileNotPrivate", |password, _| {
            fs::set_permissions(password, fs::Permissions::from_mode(0o640)).unwrap();
        }),
        ("PasswordFileNotPrivate", |password, _| {
            let real = password.with_extension("real");
            fs::rename(password, &real).unwrap();
            std::os::unix::fs::symlink(real, password).unwrap();
        }),
        ("InvalidPassword", |password, _| {
            fs::write(password, "two\nlines").unwrap();
        }),
        ("PasswordFileNotPrivate", |password, _| {
            replace_with_fifo(password)
        }),
        ("InvalidPassword", |password, _| {
            fs::write(password, "").unwrap()
        }),
        ("InvalidPassword", |password, _| {
            fs::write(password, [b'x'; 1025]).unwrap()
        }),
        (r#"Read("ca_file", NotFound)"#, |_, ca| {
            fs::remove_file(ca).unwrap()
        }),
        ("InvalidCaFile", |_, ca| replace_with_fifo(ca)),
        ("InvalidCaFile", |_, ca| {
            fs::write(ca, "no certificate").unwrap();
        }),
        ("InvalidCaFile", |_, ca| {
            fs::write(
                ca,
                "-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----\n",
            )
            .unwrap();
        }),
    ];
    for (expected, spoil) in cases {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        fs::copy(fixture("ca.pem"), &ca).unwrap();
        let (home, settings) = direct_settings(1, 1, ca.to_str().unwrap());
        assert!(Smtp::new(&settings.forwarding[0], &Stop::new()).is_ok());
        spoil(&home.path("sevdesk-password"), &ca);
        let (send, result) = std::sync::mpsc::channel();
        // Not joined: opening a FIFO could block forever.
        thread::spawn(move || {
            let error = Smtp::new(&settings.forwarding[0], &Stop::new()).err();
            send.send(error.map(|error| format!("{error:?}"))).unwrap();
        });
        let error = result
            .recv_timeout(Duration::from_secs(2))
            .expect("setup blocked");
        assert_eq!(error.as_deref(), Some(expected));
    }
}

#[test]
fn smtp_times_out_a_trickled_tls_handshake() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = thread::spawn(move || {
        let mut socket = listener.accept().unwrap().0;
        let mut tls = ServerConnection::new(server_tls("server.pem")).unwrap();
        while !tls.wants_write() {
            tls.read_tls(&mut socket).unwrap();
            tls.process_new_packets().unwrap();
        }
        let mut hello = Vec::new();
        while tls.wants_write() {
            tls.write_tls(&mut hello).unwrap();
        }
        let sent = hello
            .iter()
            .take_while(|byte| {
                sleep(Duration::from_millis(20));
                socket.write_all(&[**byte]).is_ok()
            })
            .count();
        (sent, hello.len())
    });
    let start = Instant::now();
    let error = direct(port, 1, "ca.pem", None, PDF, &Stop::new()).unwrap_err();
    let elapsed = start.elapsed();
    assert!(matches!(error, SendError::Transient(_)));
    assert_eq!(error.to_string(), "cannot SMTP greeting: timed out");
    assert!(
        (Duration::from_secs(1)..Duration::from_secs(2)).contains(&elapsed),
        "{elapsed:?}"
    );
    let (sent, all) = peer.join().unwrap();
    assert!((2..all).contains(&sent), "{sent} of {all} bytes sent");
}

#[test]
fn smtp_never_sends_credentials_to_untrusted_or_wrong_name_peers() {
    for (leaf, ca) in [
        ("server.pem", "other-ca.pem"),
        ("other-name.pem", "ca.pem"),
        ("server.pem", ""), // the system's roots
    ] {
        let peer = SmtpPeer::start_as(leaf, SEV_LOGIN, |_, _| Action::Normal);
        let error = direct(peer.port, 1, ca, None, PDF, &Stop::new()).unwrap_err();
        assert!(matches!(
            error,
            SendError::Transient(SendCause::Connection(MailError::Connection {
                cause: ConnectionCause::Tls,
                ..
            }))
        ));
        let stage = || peer.stages.recv_timeout(BOUND).unwrap().1;
        assert_eq!([stage(), stage()], [Stage::Greeting, Stage::Closed]);
    }
}

#[test]
fn smtp_body_write_is_bounded_and_interruptible_before_the_marker() {
    let bytes = vec![b'x'; 16 * 1024 * 1024];
    for cancel in [false, true] {
        let peer = SmtpPeer::start(|_, stage| {
            if stage == Stage::Body {
                Action::Hold
            } else {
                Action::Normal
            }
        });
        let stop = Stop::new();
        let timeout = if cancel { 20 } else { 1 };
        let port = peer.port;
        thread::scope(|scope| {
            // One Stop ends every blocked send.
            let sends: Vec<_> = (0..if cancel { 2 } else { 1 })
                .map(|_| scope.spawn(|| direct(port, timeout, "ca.pem", None, &bytes, &stop)))
                .collect();
            for _ in &sends {
                peer.reached(Stage::Body);
            }
            let start = Instant::now();
            if cancel {
                sleep(Duration::from_millis(300)); // until both writes block
                assert!(sends.iter().all(|send| !send.is_finished()));
                stop.trigger();
            }
            for send in sends {
                let error = send.join().unwrap().unwrap_err();
                assert!(start.elapsed() < Duration::from_secs(4));
                assert!(matches!(
                    (cancel, error),
                    (
                        true,
                        SendError::Transient(SendCause::Connection(MailError::Stopped))
                    ) | (
                        false,
                        SendError::Transient(SendCause::Connection(MailError::Connection {
                            cause: ConnectionCause::TimedOut,
                            ..
                        }))
                    )
                ));
            }
        });
        assert!(peer.submissions.try_recv().is_err());
    }
}
