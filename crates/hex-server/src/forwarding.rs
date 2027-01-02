//! One worker per enabled target. No network call holds a state-store lock.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use hex_adapters::clock::SystemClock;
use hex_adapters::diagnose;
use hex_adapters::mail_transport::Stop;
use hex_application::Clock;
use hex_application::forwarding::{
    ForwardDocument, ForwardingError, ForwardingOutcome, ForwardingStore, SendDocument, SendError,
};
use hex_domain::{ForwardingTarget, OccurredAt};

use crate::extraction::Documents;

const MAX_WAIT: Duration = Duration::from_secs(60);
const TARGET_PAUSE: Duration = Duration::from_secs(600);

pub(super) trait WorkerStop {
    fn is_stopped(&self) -> bool;
    fn sleep(&self, duration: Duration) -> bool;
}

impl WorkerStop for Stop {
    fn is_stopped(&self) -> bool {
        Stop::is_stopped(self)
    }

    fn sleep(&self, duration: Duration) -> bool {
        Stop::sleep(self, duration)
    }
}

pub(super) fn run(
    documents: &Documents<'_>,
    store: &dyn ForwardingStore,
    sender: &dyn SendDocument,
    target: ForwardingTarget,
    wake: Receiver<()>,
    stop: &dyn WorkerStop,
    retention: Duration,
) {
    'pass: while !stop.is_stopped() {
        let mut next = None;
        let mut store_error = false;
        if let Some(documents) = documents.store.get() {
            let forward = ForwardDocument {
                store,
                documents,
                sender,
                clock: &SystemClock,
                target,
                retention,
            };
            match store.pending_forwarding(target) {
                Err(error) => {
                    diagnose!(
                        "hex-server: Forwarding {target}: cannot scan pending Documents: {error}"
                    );
                    store_error = true;
                }
                Ok(pending) => {
                    for error in pending.iter().filter_map(|row| row.as_ref().err()) {
                        diagnose!(
                            "hex-server: Forwarding {target}: cannot read pending Document {error}"
                        );
                    }
                    for item in pending.into_iter().flatten() {
                        if stop.is_stopped() {
                            return;
                        }
                        if item.due > SystemClock.now() {
                            earlier(&mut next, item.due);
                            continue;
                        }
                        let id = item.document;
                        let result = forward.forward(item);
                        let outcome = match &result {
                            Ok((_, outcome)) => Some(outcome),
                            Err(error) => error.outcome.as_ref(),
                        };
                        let attempt_error = match outcome {
                            Some(ForwardingOutcome::Retry { error, .. }) => Some(error),
                            Some(ForwardingOutcome::Failed { error, .. }) => error.as_ref(),
                            _ => None,
                        };
                        match &result {
                            Ok((run, ForwardingOutcome::Succeeded)) => {
                                diagnose!(
                                    "hex-server: forwarded {id} to {target} (run {run}): SMTP handoff confirmed"
                                );
                            }
                            Ok((run, ForwardingOutcome::Retry { due, error })) => {
                                diagnose!(
                                    "hex-server: Forwarding {id} to {target} (run {run}) will retry at Unix ms {}: {error}",
                                    due.unix_millis()
                                );
                                earlier(&mut next, *due);
                            }
                            Ok((run, ForwardingOutcome::Failed { failure, error })) => {
                                if let Some(error) = error {
                                    diagnose!(
                                        "hex-server: Forwarding {id} to {target} (run {run}) failed: {failure}; {error}"
                                    );
                                } else {
                                    diagnose!(
                                        "hex-server: Forwarding {id} to {target} (run {run}) failed: {failure}"
                                    );
                                }
                            }
                            Err(error) => {
                                diagnose!(
                                    "hex-server: Forwarding {id} to {target} (run {}): {error}",
                                    error.run
                                );
                                store_error = true;
                            }
                        }
                        match attempt_error {
                            Some(ForwardingError::Send(SendError::Unauthorized { .. })) => {
                                diagnose!(
                                    "hex-server: Forwarding {target} stopped until restart: credentials refused"
                                );
                                return;
                            }
                            Some(ForwardingError::Send(SendError::TargetRefused { .. })) => {
                                diagnose!(
                                    "hex-server: Forwarding {target} paused for 10 minutes: server refused the target"
                                );
                                if !stop.sleep(TARGET_PAUSE) {
                                    return;
                                }
                                continue 'pass;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if store_error {
            if !stop.sleep(MAX_WAIT) {
                return;
            }
        } else {
            let wait = wait_until_due(next, SystemClock.now());
            if !stop.is_stopped() && wake.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected)
            {
                return;
            }
        }
    }
}

fn wait_until_due(next: Option<OccurredAt>, now: OccurredAt) -> Duration {
    next.map_or(MAX_WAIT, |due| {
        Duration::from_millis(due.unix_millis().saturating_sub(now.unix_millis())).min(MAX_WAIT)
    })
}

fn earlier(next: &mut Option<OccurredAt>, due: OccurredAt) {
    *next = Some(next.map_or(due, |other| other.min(due)));
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc::{Sender, channel, sync_channel};
    use std::sync::{Mutex, OnceLock};
    use std::thread;
    use std::time::Instant;

    use hex_adapters::documents::SqliteDocumentStore;
    use hex_application::forwarding::{
        ForwardingAttempt, MAX_FORWARDING_ATTEMPTS, PendingForwarding, PendingForwardingError,
        SendCause,
    };
    use hex_application::{ConnectionCause, Document, DocumentStore, LedgerError, MailError};
    use hex_domain::{DocumentId, DocumentType, ForwardingFailure, IntakeId, PartPosition, RunId};
    use tempfile::TempDir;

    use super::*;
    use crate::extraction::SharedDocuments;

    const TARGET: ForwardingTarget = ForwardingTarget::SevDesk;
    const RETENTION: Duration = Duration::from_secs(86_400);

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Scan,
        Begin(DocumentId, OccurredAt),
        Send,
        Defer(DocumentId, OccurredAt),
        Finish(DocumentId, Option<ForwardingFailure>),
        Sleep(Duration),
    }

    struct ControlledStop<'a> {
        stop: &'a Stop,
        calls: Sender<Call>,
        release: Receiver<()>,
    }

    impl WorkerStop for ControlledStop<'_> {
        fn is_stopped(&self) -> bool {
            self.stop.is_stopped()
        }

        fn sleep(&self, duration: Duration) -> bool {
            self.calls.send(Call::Sleep(duration)).unwrap();
            self.release.recv_timeout(Duration::from_secs(5)).is_ok() && !self.is_stopped()
        }
    }

    /// Lists `pending`, or fails the scan without any.
    struct Fake<'a> {
        calls: Sender<Call>,
        pending: Vec<Result<PendingForwarding, &'static str>>,
        first_scan: Mutex<Option<Result<PendingForwarding, LedgerError>>>,
        send_error: Mutex<Option<SendError>>,
        record: bool,
        /// Triggered while sending.
        stop: Option<&'a Stop>,
    }

    impl ForwardingStore for Fake<'_> {
        fn pending_forwarding(
            &self,
            _: ForwardingTarget,
        ) -> Result<Vec<Result<PendingForwarding, PendingForwardingError>>, LedgerError> {
            self.calls.send(Call::Scan).unwrap();
            if let Some(first) = self.first_scan.lock().unwrap().take() {
                return first.map(|row| vec![Ok(row)]);
            }
            if self.pending.is_empty() {
                return Err(LedgerError::InUse);
            }
            Ok(self
                .pending
                .iter()
                .map(|row| {
                    row.map_err(|field| {
                        PendingForwardingError::Document(document(2), LedgerError::Corrupt(field))
                    })
                })
                .collect())
        }
        fn begin_forwarding(
            &self,
            _: ForwardingTarget,
            pending: PendingForwarding,
            _: RunId,
            now: OccurredAt,
            _: OccurredAt,
        ) -> Result<(), LedgerError> {
            self.calls.send(Call::Begin(pending.document, now)).unwrap();
            Ok(())
        }
        fn defer_forwarding(
            &self,
            _: ForwardingTarget,
            id: DocumentId,
            _: RunId,
            due: OccurredAt,
        ) -> Result<(), LedgerError> {
            if self.record {
                self.calls.send(Call::Defer(id, due)).unwrap();
                Ok(())
            } else {
                Err(LedgerError::InUse)
            }
        }
        fn finish_forwarding(
            &self,
            _: ForwardingTarget,
            id: DocumentId,
            _: RunId,
            failure: Option<ForwardingFailure>,
        ) -> Result<(), LedgerError> {
            if self.record {
                self.calls.send(Call::Finish(id, failure)).unwrap();
                Ok(())
            } else {
                Err(LedgerError::InUse)
            }
        }
    }

    impl SendDocument for Fake<'_> {
        fn send(&self, _: DocumentId, _: &Document<'_>, _: OccurredAt) -> Result<(), SendError> {
            self.calls.send(Call::Send).unwrap();
            if let Some(stop) = self.stop {
                stop.trigger();
            }
            self.send_error.lock().unwrap().take().map_or(Ok(()), Err)
        }
    }

    fn document(part: u32) -> DocumentId {
        DocumentId::derive(IntakeId::derive(b"worker"), PartPosition::new(part))
    }

    fn pending(part: u32, due: u64) -> PendingForwarding {
        PendingForwarding {
            document: document(part),
            attempt: None,
            due: OccurredAt::from_unix_millis(due),
        }
    }

    /// An open Document store holding both Documents.
    fn stored(dir: &TempDir) -> Documents<'_> {
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        for part in [1, 2] {
            let pdf = Document {
                kind: DocumentType::Pdf,
                name: None,
                bytes: b"%PDF".as_slice().into(),
            };
            store.put(document(part), &pdf, SystemClock.now()).unwrap();
        }
        Documents {
            state: dir.path(),
            store: OnceLock::from(SharedDocuments::new(store)),
        }
    }

    #[test]
    fn a_failed_scan_waits_despite_a_wake_and_stops_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let documents = stored(&dir);
        let (calls, seen) = channel();
        let fake = Fake {
            calls,
            pending: vec![],
            first_scan: Mutex::default(),
            send_error: Mutex::default(),
            record: false,
            stop: None,
        };
        let (wake, woken) = sync_channel(1);
        wake.send(()).unwrap();
        let stop = Stop::new();
        thread::scope(|scope| {
            let worker =
                scope.spawn(|| run(&documents, &fake, &fake, TARGET, woken, &stop, RETENTION));
            let first = seen.recv_timeout(Duration::from_secs(5));
            let second = seen.recv_timeout(Duration::from_millis(300));
            let stopping = Instant::now();
            stop.trigger();
            worker.join().unwrap();
            assert!(stopping.elapsed() < Duration::from_secs(2));
            assert_eq!(first, Ok(Call::Scan));
            assert!(second.is_err(), "{second:?} despite the failed scan");
        });
    }

    #[test]
    fn the_same_worker_resumes_after_target_and_store_pauses_without_a_wake() {
        let dir = tempfile::tempdir().unwrap();
        let documents = stored(&dir);
        for (refused, seconds) in [(true, 600), (false, 60)] {
            let (calls, seen) = channel();
            let fake = Fake {
                calls: calls.clone(),
                pending: vec![Ok(pending(2, 0))],
                first_scan: Mutex::new(Some(if refused {
                    Ok(pending(1, 0))
                } else {
                    Err(LedgerError::InUse)
                })),
                send_error: Mutex::new(refused.then_some(SendError::TargetRefused {
                    stage: "SMTP RCPT TO",
                    code: 550,
                })),
                record: true,
                stop: None,
            };
            let (release, released) = channel();
            let stop = Stop::new();
            let controlled = ControlledStop {
                stop: &stop,
                calls,
                release: released,
            };
            let (wake, woken) = sync_channel(1);
            let receive = || seen.recv_timeout(Duration::from_secs(2));
            thread::scope(|scope| {
                let documents = &documents;
                let worker = scope.spawn(move || {
                    run(
                        documents,
                        &fake,
                        &fake,
                        TARGET,
                        woken,
                        &controlled,
                        RETENTION,
                    );
                });
                let first = receive();
                let refused_attempt = refused.then(|| [(); 3].map(|()| receive()));
                let pause = receive();
                let queued = seen.try_recv();
                let _ = release.send(());
                let resumed = [(); 4].map(|()| receive());
                stop.trigger();
                drop(release);
                drop(wake);
                worker.join().unwrap();

                assert_eq!(first, Ok(Call::Scan));
                if let Some(attempt) = refused_attempt {
                    assert!(
                        matches!(
                            &attempt,
                            [Ok(Call::Begin(id, _)), Ok(Call::Send), Ok(Call::Defer(deferred, _))]
                                if *id == document(1) && id == deferred
                        ),
                        "{attempt:?}"
                    );
                }
                assert_eq!(pause, Ok(Call::Sleep(Duration::from_secs(seconds))));
                assert_eq!(queued, Err(std::sync::mpsc::TryRecvError::Empty));
                assert!(
                    matches!(
                        &resumed,
                        [Ok(Call::Scan), Ok(Call::Begin(id, _)), Ok(Call::Send), Ok(Call::Finish(finished, None))]
                            if *id == document(2) && id == finished
                    ),
                    "{seconds}s pause: {resumed:?}"
                );
            });
        }
    }

    #[test]
    fn an_ordinary_retry_does_not_delay_the_next_due_document() {
        let dir = tempfile::tempdir().unwrap();
        let documents = stored(&dir);
        for (case, error) in [
            (
                "Transient",
                SendError::Transient(SendCause::Reply {
                    stage: "SMTP final reply",
                    code: 451,
                }),
            ),
            (
                "Uncertain",
                SendError::Uncertain(SendCause::Connection(MailError::Connection {
                    during: "SMTP final reply",
                    cause: ConnectionCause::Closed,
                })),
            ),
        ] {
            let (calls, seen) = channel();
            let fake = Fake {
                calls: calls.clone(),
                pending: vec![Ok(pending(1, 0)), Ok(pending(2, 0))],
                first_scan: Mutex::default(),
                send_error: Mutex::new(Some(error)),
                record: true,
                stop: None,
            };
            let (release, released) = channel();
            let stop = Stop::new();
            let controlled = ControlledStop {
                stop: &stop,
                calls,
                release: released,
            };
            let (wake, woken) = sync_channel(1);
            thread::scope(|scope| {
                let documents = &documents;
                scope.spawn(move || {
                    run(
                        documents,
                        &fake,
                        &fake,
                        TARGET,
                        woken,
                        &controlled,
                        RETENTION,
                    );
                });
                let pass = [(); 7].map(|()| seen.recv_timeout(Duration::from_secs(2)));
                stop.trigger();
                drop(release);
                drop(wake);

                assert!(
                    matches!(
                        pass,
                        [
                            Ok(Call::Scan),
                            Ok(Call::Begin(first, _)),
                            Ok(Call::Send),
                            Ok(Call::Defer(deferred, _)),
                            Ok(Call::Begin(second, _)),
                            Ok(Call::Send),
                            Ok(Call::Finish(finished, None)),
                        ] if first == document(1) && deferred == first
                            && second == document(2) && finished == second
                    ),
                    "{case}: {pass:?}"
                );
            });
        }
    }

    #[test]
    fn the_earliest_waiting_document_is_tried_when_due_without_a_wake() {
        let dir = tempfile::tempdir().unwrap();
        let documents = stored(&dir);
        for earliest_first in [true, false] {
            let (calls, seen) = channel();
            let due = SystemClock.now().unix_millis() + 2_000;
            let mut rows = vec![Ok(pending(1, due)), Ok(pending(2, due + 3_600_000))];
            if !earliest_first {
                rows.reverse();
            }
            let fake = Fake {
                calls,
                pending: rows,
                first_scan: Mutex::default(),
                send_error: Mutex::default(),
                record: false,
                stop: None,
            };
            let (wake, woken) = sync_channel(1);
            let stop = Stop::new();
            thread::scope(|scope| {
                scope.spawn(|| run(&documents, &fake, &fake, TARGET, woken, &stop, RETENTION));
                let first = seen.recv_timeout(Duration::from_secs(5));
                let second = seen.recv_timeout(Duration::from_secs(5));
                let begun = seen.recv_timeout(Duration::from_secs(2));
                stop.trigger();
                drop(wake);
                assert_eq!((first, second), (Ok(Call::Scan), Ok(Call::Scan)));
                let Ok(Call::Begin(id, at)) = begun else {
                    panic!("expected one due Document, got {begun:?}");
                };
                assert_eq!(id, document(1));
                assert!(at.unix_millis() >= due);
            });
        }
    }

    #[test]
    fn a_corrupt_row_does_not_stop_its_sibling_and_an_unrecorded_outcome_waits_despite_a_wake() {
        let dir = tempfile::tempdir().unwrap();
        let documents = stored(&dir);
        let (calls, seen) = channel();
        let fake = Fake {
            calls,
            pending: vec![Err("Forwarding run"), Ok(pending(1, 0))],
            first_scan: Mutex::default(),
            send_error: Mutex::default(),
            record: false,
            stop: None,
        };
        let (wake, woken) = sync_channel(1);
        wake.send(()).unwrap();
        let stop = Stop::new();
        thread::scope(|scope| {
            scope.spawn(|| run(&documents, &fake, &fake, TARGET, woken, &stop, RETENTION));
            let pass = [(); 3].map(|()| seen.recv_timeout(Duration::from_secs(2)));
            let next = seen.recv_timeout(Duration::from_millis(300));
            stop.trigger();
            drop(wake);
            assert!(
                matches!(
                    &pass,
                    [Ok(Call::Scan), Ok(Call::Begin(id, _)), Ok(Call::Send)] if *id == document(1)
                ),
                "{pass:?}"
            );
            assert!(next.is_err(), "{next:?} despite the unrecorded outcome");
        });
    }

    #[test]
    fn stop_during_a_send_starts_no_further_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let documents = stored(&dir);
        let (calls, seen) = channel();
        let stop = Stop::new();
        let fake = Fake {
            calls,
            pending: vec![Ok(pending(1, 0)), Ok(pending(2, 0))],
            first_scan: Mutex::default(),
            send_error: Mutex::default(),
            record: false,
            stop: Some(&stop),
        };
        let (_wake, woken) = sync_channel(1);
        run(&documents, &fake, &fake, TARGET, woken, &stop, RETENTION);
        let calls = seen.try_iter().collect::<Vec<_>>();
        assert!(
            matches!(
                calls.as_slice(),
                [Call::Scan, Call::Begin(id, _), Call::Send] if *id == document(1)
            ),
            "{calls:?}"
        );
    }

    #[test]
    fn the_wait_until_due_is_capped_at_sixty_seconds() {
        let now = OccurredAt::from_unix_millis(100_000);
        for (due, millis) in [
            (None, 60_000),
            (Some(99_999), 0),
            (Some(100_000), 0),
            (Some(159_999), 59_999),
            (Some(160_000), 60_000),
            (Some(3_700_000), 60_000),
        ] {
            assert_eq!(
                wait_until_due(due.map(OccurredAt::from_unix_millis), now),
                Duration::from_millis(millis),
                "due at {due:?}"
            );
        }
    }

    #[test]
    fn a_closed_wake_channel_ends_the_worker_with_a_future_document() {
        let dir = tempfile::tempdir().unwrap();
        let documents = stored(&dir);
        let (calls, seen) = channel();
        let fake = Fake {
            calls,
            pending: vec![Ok(pending(1, SystemClock.now().unix_millis() + 3_600_000))],
            first_scan: Mutex::default(),
            send_error: Mutex::default(),
            record: false,
            stop: None,
        };
        let (wake, woken) = sync_channel(1);
        let stop = Stop::new();
        thread::scope(|scope| {
            let (done, ended) = channel();
            let (documents, fake, stop) = (&documents, &fake, &stop);
            scope.spawn(move || {
                run(documents, fake, fake, TARGET, woken, stop, RETENTION);
                done.send(()).unwrap();
            });
            let first = seen.recv_timeout(Duration::from_secs(5));
            drop(wake);
            let ended = ended.recv_timeout(Duration::from_secs(1));
            if ended.is_err() {
                stop.trigger();
            }
            assert_eq!(
                ended,
                Ok(()),
                "the worker did not end on wake channel closure"
            );
            assert!(!stop.is_stopped());
            assert_eq!(first, Ok(Call::Scan));
            assert_eq!(seen.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        });
    }

    #[test]
    fn target_refusal_pauses_before_the_next_due_document_despite_a_wake() {
        let dir = tempfile::tempdir().unwrap();
        let documents = stored(&dir);
        for (exhausted, record) in [(false, true), (true, true), (false, false), (true, false)] {
            let (calls, seen) = channel();
            let first = PendingForwarding {
                attempt: exhausted.then(|| ForwardingAttempt {
                    run: RunId::generate(),
                    count: MAX_FORWARDING_ATTEMPTS - 1,
                }),
                ..pending(1, 0)
            };
            let fake = Fake {
                calls,
                pending: vec![Ok(first), Ok(pending(2, 0))],
                first_scan: Mutex::default(),
                send_error: Mutex::new(Some(SendError::TargetRefused {
                    stage: "SMTP RCPT TO",
                    code: 550,
                })),
                record,
                stop: None,
            };
            let (wake, woken) = sync_channel(1);
            wake.send(()).unwrap();
            let stop = Stop::new();
            thread::scope(|scope| {
                let worker =
                    scope.spawn(|| run(&documents, &fake, &fake, TARGET, woken, &stop, RETENTION));
                let pass = [(); 3].map(|()| seen.recv_timeout(Duration::from_secs(2)));
                let written = record.then(|| seen.recv_timeout(Duration::from_secs(2)));
                let next = seen.recv_timeout(Duration::from_millis(300));
                let stopping = Instant::now();
                stop.trigger();
                worker.join().unwrap();
                assert!(stopping.elapsed() < Duration::from_secs(2));
                let [Ok(Call::Scan), Ok(Call::Begin(id, at)), Ok(Call::Send)] = pass else {
                    panic!("expected one attempt, got {pass:?}");
                };
                assert_eq!(id, first.document);
                if record && exhausted {
                    assert_eq!(
                        written,
                        Some(Ok(Call::Finish(id, Some(ForwardingFailure::Exhausted))))
                    );
                } else if record {
                    assert!(
                        matches!(written, Some(Ok(Call::Defer(actual, due)))
                        if id == actual && due.unix_millis() >= at.unix_millis() + 5_000),
                        "{written:?}"
                    );
                }
                assert!(
                    matches!(next, Err(RecvTimeoutError::Timeout)),
                    "{next:?} despite target refusal (exhausted={exhausted}, recorded={record})"
                );
            });
        }
    }

    #[test]
    fn refused_credentials_stop_the_target_even_if_unrecorded() {
        let dir = tempfile::tempdir().unwrap();
        let documents = stored(&dir);
        let (calls, seen) = channel();
        let fake = Fake {
            calls,
            pending: vec![Ok(pending(1, 0)), Ok(pending(2, 0))],
            first_scan: Mutex::default(),
            send_error: Mutex::new(Some(SendError::Unauthorized {
                stage: "SMTP AUTH",
                code: 535,
            })),
            record: false,
            stop: None,
        };
        let (_wake, woken) = sync_channel(1);
        let stop = Stop::new();
        thread::scope(|scope| {
            let (done, ended) = channel();
            let (documents, fake, stop) = (&documents, &fake, &stop);
            scope.spawn(move || {
                run(documents, fake, fake, TARGET, woken, stop, RETENTION);
                done.send(()).unwrap();
            });
            let ended = ended.recv_timeout(Duration::from_secs(5));
            stop.trigger();
            assert_eq!(ended, Ok(()), "the worker did not end by itself");
        });
        let calls = seen.try_iter().collect::<Vec<_>>();
        assert!(
            matches!(
                calls.as_slice(),
                [Call::Scan, Call::Begin(id, _), Call::Send] if *id == document(1)
            ),
            "{calls:?}"
        );
    }
}
