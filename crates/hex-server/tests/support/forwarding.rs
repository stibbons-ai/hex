//! Real process walkthroughs and SMTP contracts using the same controlled TLS peer.

use hex_adapters::config;
use hex_adapters::intake::ForwardingState;
use hex_adapters::mail_transport::Stop;
use hex_adapters::smtp::Smtp;
use hex_application::ReadEmail;
use hex_application::forwarding::{SendCause, SendDisposition, SendDocument};
use hex_domain::{ForwardingFailure, ForwardingTarget};

use super::smtp_peer::{Action, SmtpPeer, Stage, Submission};
use super::*;

const FROM: &str = "out@example.test";
const SEV: &str = "sevdesk@example.test";
const PAPER: &str = "paperless@example.test";
const SERVER_TEXT: &str = "SENTINEL-smtp-reply";
const NAME: &str = "SENTINEL-café.pdf";
const PDF: &[u8] = b"%PDF-1.7 SENTINEL-document-content\x00\xff";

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
    let password = home.path(if enabled {
        "password"
    } else {
        "no-smtp-password"
    });
    format!(
        "[forwarding.{name}]\nenabled = {enabled}\nhost = '127.0.0.1'\nport = {port}\n\
        user = 'smtp-user'\npassword_file = '{}'\nca_file = '{}'\nfrom = '{FROM}'\nto = '{to}'\ntimeout_secs = {timeout}\n",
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
    let paper = SmtpPeer::start(|_, _| Action::Normal);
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
    home.assert_private_log(&log, &[NAME, SERVER_TEXT, "SENTINEL-document-content"]);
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
    let paper = SmtpPeer::start(|_, _| Action::Normal);
    let home = Home::new(&imap, "");
    setup(&home, &imap, &both(&home, &sev, &paper, true));
    let log_path = home.path("forwarding.log");
    let running = home.spawn_logged(&log_path);
    imap.deliver(pdf("stalled"), vec![]);
    let unconfirmed = sev.next();
    imap.deliver(pdf("while-stalled"), vec![]);
    imap.wait_for("both deliveries moved", |s| s.folder(ACCEPTED).len() == 2);
    for _ in 0..2 {
        assert_envelope(&paper.next(), PAPER, "paperless-ngx");
    }
    wait_for_log(&log_path, |log| {
        log.matches("SMTP handoff confirmed").count() == 2
    });
    assert!(home.status().starts_with("status running"));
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
    let paper = SmtpPeer::start(|i, at| {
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
    home.assert_private_log(&log, &[SERVER_TEXT, "SENTINEL-document-content"]);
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
    let imap = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![
            message(1, vec![], pdf("rejected")),
            message(2, vec![], pdf("sibling")),
        ],
    );
    let sev = SmtpPeer::start(|i, at| {
        if i == 0 && at == Stage::End {
            Action::Reply("550 SENTINEL-smtp-reply\r\n")
        } else {
            Action::Normal
        }
    });
    let paper = SmtpPeer::start(|i, at| {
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
    home.assert_private_log(&log, &[SERVER_TEXT]);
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

#[test]
fn forwarding_absent_or_disabled_never_connects_and_enabling_drains_the_backlog() {
    let imap = Peer::start(
        "IMAP4rev1 MOVE IDLE",
        vec![message(1, vec![], pdf("backlog"))],
    );
    let sev = SmtpPeer::start(|_, _| Action::Normal);
    let paper = SmtpPeer::start(|_, _| Action::Normal);
    let home = Home::new(&imap, "");
    let log_path = home.path("forwarding.log");
    for (i, settings) in [String::new(), both(&home, &sev, &paper, false)]
        .into_iter()
        .enumerate()
    {
        setup(&home, &imap, &settings);
        let running = home.spawn_logged(&log_path);
        if i == 1 {
            imap.deliver(pdf("still-disabled"), vec![]);
        }
        wait_for_log(&log_path, |log| log.contains("extracted 1 Document(s)"));
        assert!(home.status().starts_with("status running"));
        running.stop();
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
        &(target(&home, "sevdesk", sev.port, SEV, true, 10) + &unavailable),
    );
    let running = home.spawn_logged(&log_path);
    for _ in 0..2 {
        assert_envelope(&sev.next(), SEV, "sevdesk");
    }
    wait_for_log(&log_path, |log| {
        log.matches("SMTP handoff confirmed").count() == 2
    });
    running.stop();
    assert_eq!((sev.count(), paper.count()), (2, 0));
}

fn direct(
    port: u16,
    timeout: u16,
    ca: &str,
    name: Option<&str>,
    bytes: &[u8],
    stop: &Stop,
) -> Result<(), hex_application::forwarding::SendError> {
    let (_home, settings) = direct_settings(port, timeout, ca);
    Smtp::new(&settings.forwarding[0], stop).unwrap().send(
        document_id(),
        &Document {
            kind: DocumentType::Pdf,
            name: name.map(Into::into),
            bytes: bytes.into(),
        },
        OccurredAt::from_unix_millis(0),
    )
}

fn direct_settings(port: u16, timeout: u16, ca: &str) -> (Home, config::Settings) {
    let home = Home::isolated();
    let target = target(&home, "sevdesk", port, SEV, true, timeout).replace(
        fixture("ca.pem").to_str().unwrap(),
        fixture(ca).to_str().unwrap(),
    );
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
    for name in [
        Some("x\r\nBcc: extra@example.test\\\".pdf"),
        Some("café.pdf"),
        Some(long.as_str()),
        None,
    ] {
        direct(peer.port, 1, "ca.pem", name, PDF, &Stop::new()).unwrap();
        let message = peer.next();
        assert_envelope(&message, SEV, "sevdesk");
        assert!(!message.message.windows(5).any(|line| line == b"\nBcc:"));
        let expected = name
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}.pdf", document_id()));
        assert_eq!(
            attachment(&message),
            (expected, "application/pdf".into(), PDF.to_vec())
        );
    }
}

#[test]
fn smtp_auth_challenges_when_the_initial_response_would_exceed_the_line_limit() {
    let peer = SmtpPeer::start(|_, _| Action::Normal);
    let (home, settings) = direct_settings(peer.port, 1, "ca.pem");
    fs::write(home.path("password"), "x".repeat(1024)).unwrap();
    Smtp::new(&settings.forwarding[0], &Stop::new())
        .unwrap()
        .send(
            document_id(),
            &Document {
                kind: DocumentType::Pdf,
                name: None,
                bytes: PDF.into(),
            },
            OccurredAt::from_unix_millis(0),
        )
        .unwrap();
    assert_envelope(&peer.next(), SEV, "sevdesk");
}

#[test]
fn smtp_rejects_an_extra_reply_before_the_end_of_data() {
    let peer = SmtpPeer::start(|_, stage| match stage {
        Stage::Data => Action::Reply("354 continue\r\n250 premature\r\n"),
        _ => Action::Normal,
    });
    let error = direct(peer.port, 1, "ca.pem", None, PDF, &Stop::new()).unwrap_err();
    assert_eq!(error.disposition, SendDisposition::Transient);
    assert!(matches!(
        error.cause,
        SendCause::Connection(hex_application::MailError::Connection {
            during: "SMTP DATA",
            cause: hex_application::ConnectionCause::Protocol,
        })
    ));
}

#[test]
fn smtp_classifies_scripted_faults_at_every_reply_stage() {
    use SendDisposition::{Rejected, Transient, Unauthorized, Uncertain};
    thread::scope(|scope| {
        for stage in [
            Stage::Greeting,
            Stage::Ehlo,
            Stage::Auth,
            Stage::Mail,
            Stage::Rcpt,
            Stage::Data,
            Stage::End,
        ] {
            scope.spawn(move || {
                for (action, expected) in [
                    (Action::Reply("451 SENTINEL-smtp-reply\r\n"), Transient),
                    (
                        Action::Reply("535 SENTINEL-smtp-reply\r\n"),
                        if stage == Stage::Auth {
                            Unauthorized
                        } else {
                            Rejected
                        },
                    ),
                    (
                        Action::Close,
                        if stage == Stage::End {
                            Uncertain
                        } else {
                            Transient
                        },
                    ),
                    (
                        Action::Hold,
                        if stage == Stage::End {
                            Uncertain
                        } else {
                            Transient
                        },
                    ),
                    (
                        Action::Reply("250-SENTINEL-smtp-reply\r\n251 wrong continuation\r\n"),
                        if stage == Stage::End {
                            Uncertain
                        } else {
                            Transient
                        },
                    ),
                ] {
                    let peer = SmtpPeer::start(
                        move |_, at| if at == stage { action } else { Action::Normal },
                    );
                    let error =
                        direct(peer.port, 1, "ca.pem", None, PDF, &Stop::new()).unwrap_err();
                    assert_eq!(error.disposition, expected, "{stage:?}: {error}");
                    assert!(!format!("{error} {error:?}").contains(SERVER_TEXT));
                }
            });
        }
    });
}

#[test]
fn smtp_never_sends_credentials_to_untrusted_or_wrong_name_peers() {
    for (leaf, ca) in [("server.pem", "other-ca.pem"), ("other-name.pem", "ca.pem")] {
        let peer = SmtpPeer::start_as(leaf, |_, _| Action::Normal);
        let error = direct(peer.port, 1, ca, None, PDF, &Stop::new()).unwrap_err();
        assert!(matches!(
            error.cause,
            SendCause::Connection(hex_application::MailError::Connection {
                cause: hex_application::ConnectionCause::Tls,
                ..
            })
        ));
        assert_eq!(
            peer.stages
                .try_iter()
                .map(|(_, stage)| stage)
                .collect::<Vec<_>>(),
            [Stage::Greeting]
        );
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
            let send = scope.spawn(|| direct(port, timeout, "ca.pem", None, &bytes, &stop));
            peer.reached(Stage::Body);
            let start = Instant::now();
            if cancel {
                stop.trigger();
            }
            let error = send.join().unwrap().unwrap_err();
            assert!(start.elapsed() < Duration::from_secs(4));
            assert_eq!(error.disposition, SendDisposition::Transient);
            if cancel {
                assert!(matches!(
                    error.cause,
                    SendCause::Connection(hex_application::MailError::Stopped)
                ));
            } else {
                assert!(matches!(
                    error.cause,
                    SendCause::Connection(hex_application::MailError::Connection {
                        cause: hex_application::ConnectionCause::TimedOut,
                        ..
                    })
                ));
            }
        });
        assert!(peer.submissions.try_recv().is_err());
    }
}
