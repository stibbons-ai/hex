//! Runs extraction independently of the mailbox connection and the control socket.

use std::fmt::{self, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use hex_adapters::diagnose;
use hex_adapters::documents::SqliteDocumentStore;
use hex_adapters::mail_transport::Stop;
use hex_adapters::mime::MimeEmail;
use hex_application::{
    Clock, Document, DocumentReadError, DocumentStore, DocumentStoreError, ExpireDocuments,
    ExtractDocuments, Extraction, IntakeStore, IntakeWork, LedgerError, Recorded, StoredDocument,
};
use hex_domain::{
    AcceptanceFailed, DocumentId, IntakeAccepted, MailDelivery, MailSource, OccurredAt,
};

pub(crate) const RETRY: Duration = Duration::from_secs(5 * 60);
const UTC_DAY_MILLIS: u64 = 86_400_000;

pub(crate) struct Documents<'a> {
    pub(crate) state: &'a Path,
    pub(crate) store: OnceLock<SharedDocuments>,
}

/// One SQLite connection shared by extraction and Forwarding. Returned Document bytes are
/// owned, so neither TLS nor its filesystem/clock bookkeeping holds the connection lock.
pub(crate) struct SharedDocuments(Mutex<SqliteDocumentStore>);

impl SharedDocuments {
    pub(crate) fn new(store: SqliteDocumentStore) -> Self {
        Self(Mutex::new(store))
    }
}

impl DocumentStore for SharedDocuments {
    fn put(
        &self,
        id: DocumentId,
        document: &Document<'_>,
        at: OccurredAt,
    ) -> Result<(), DocumentStoreError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put(id, document, at)
    }

    fn get(&self, id: DocumentId) -> Result<Option<StoredDocument>, DocumentReadError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
    }

    fn purge_through(&self, cutoff: OccurredAt) -> Result<usize, LedgerError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .purge_through(cutoff)
    }
}

pub(crate) fn run(
    (documents, forward): (&Documents<'_>, &[SyncSender<()>]),
    intakes: &dyn IntakeWork,
    woken: Receiver<()>,
    stop: &Stop,
    retry: Duration,
    clock: &dyn Clock,
    retention: Duration,
) {
    let reader = MimeEmail::default();
    let mut last_cleanup_day = None;
    while !stop.is_stopped() {
        let started = Instant::now();
        let opened = if documents.store.get().is_none() {
            match SqliteDocumentStore::open(documents.state) {
                Ok(store) => Some(SharedDocuments::new(store)),
                Err(error) => {
                    diagnose!(
                        "hex-server: cannot open Document store; extraction stays pending: {error}"
                    );
                    None
                }
            }
        } else {
            None
        };
        if let Some(store) = opened.as_ref().or_else(|| documents.store.get())
            && !stop.is_stopped()
        {
            if last_cleanup_day != Some(clock.now().unix_millis() / UTC_DAY_MILLIS) {
                match ExpireDocuments::new(store, clock, retention).expire() {
                    Ok((at, purged)) => {
                        last_cleanup_day = Some(at.unix_millis() / UTC_DAY_MILLIS);
                        if purged > 0 {
                            diagnose!("hex-server: expired {purged} Document(s)");
                        }
                    }
                    Err(error) => {
                        // The clock may return to the last successful day before the retry.
                        last_cleanup_day = None;
                        diagnose!("hex-server: cannot clean up expired Documents: {error}")
                    }
                }
            }
            if stop.is_stopped() {
                return;
            }
            if let Some(opened) = opened {
                assert!(
                    documents.store.set(opened).is_ok(),
                    "only extraction opens the store"
                );
                wake_forwarding(forward);
            }
            let store = documents.store.get().expect("Document store is open");
            let last = match intakes.last_pending() {
                Ok(last) => last,
                Err(error) => {
                    diagnose!("hex-server: cannot scan pending Intakes: {error}");
                    0
                }
            };
            let extract = ExtractDocuments::new(intakes, &reader, store, clock);
            let mut after = 0;
            while after < last && !stop.is_stopped() {
                let (position, row) = match intakes.next_pending(after) {
                    Ok(Some((position, row))) if position <= last => (position, row),
                    Ok(_) => break,
                    Err(error) => {
                        diagnose!("hex-server: cannot scan pending Intakes: {error}");
                        break;
                    }
                };
                if stop.is_stopped() {
                    return;
                }
                after = position;
                let id = match row {
                    Ok(id) => id,
                    Err(error) => {
                        diagnose!("hex-server: cannot read pending Intake: {error}");
                        continue;
                    }
                };
                let outcome = extract.extract(id);
                // A failed Intake can already have committed some of its handoffs.
                wake_forwarding(forward);
                match outcome {
                    Ok(None) => {}
                    Ok(Some(Extraction::Extracted(ids))) => diagnose!(
                        "hex-server: Intake {id} extracted {} Document(s): {}",
                        ids.len(),
                        DocumentIds(&ids)
                    ),
                    Ok(Some(Extraction::Failed { run, cause })) => {
                        diagnose!("hex-server: Intake {id} failed (run {run}): {cause}")
                    }
                    Err(error) => {
                        diagnose!("hex-server: Intake {id} stays pending: {error}")
                    }
                }
            }
        }
        if !stop.is_stopped()
            && woken.recv_timeout(retry.saturating_sub(started.elapsed()))
                == Err(RecvTimeoutError::Disconnected)
        {
            return;
        }
    }
}

fn wake_forwarding(forward: &[SyncSender<()>]) {
    for wake in forward {
        let _ = wake.try_send(());
    }
}

/// Writes IDs into the log without allocating a joined string for every Intake.
struct DocumentIds<'a>(&'a [DocumentId]);

impl fmt::Display for DocumentIds<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, id) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_char(' ')?;
            }
            write!(f, "{id}")?;
        }
        Ok(())
    }
}

/// Wakes extraction immediately after acceptance commits, even if MOVE is slow or fails.
pub(crate) struct WakeOnAcceptance<'a> {
    pub store: &'a dyn IntakeStore,
    pub wake: SyncSender<()>,
}

impl IntakeStore for WakeOnAcceptance<'_> {
    fn recorded(
        &self,
        source: &MailSource,
        delivery: MailDelivery,
    ) -> Result<Option<Recorded>, LedgerError> {
        self.store.recorded(source, delivery)
    }

    fn accept(
        &self,
        source: &MailSource,
        accepted: &IntakeAccepted,
        raw: &[u8],
    ) -> Result<Recorded, LedgerError> {
        let recorded = self.store.accept(source, accepted, raw)?;
        if matches!(recorded, Recorded::Accepted { repeat: false, .. }) {
            // An existing queued wake covers this Intake too; a disconnected worker must not block MOVE.
            let _ = self.wake.try_send(());
        }
        Ok(recorded)
    }

    fn refuse(
        &self,
        source: &MailSource,
        failed: &AcceptanceFailed,
    ) -> Result<Recorded, LedgerError> {
        self.store.refuse(source, failed)
    }
}

#[cfg(test)]
mod tests {
    fn run(
        state: &std::path::Path,
        intakes: &dyn IntakeWork,
        woken: Receiver<()>,
        stop: &Stop,
        retry: Duration,
        clock: &dyn Clock,
        retention: Duration,
    ) {
        super::run(
            (
                &Documents {
                    state,
                    store: OnceLock::new(),
                },
                &[],
            ),
            intakes,
            woken,
            stop,
            retry,
            clock,
            retention,
        );
    }

    use std::cell::Cell;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{channel, sync_channel};
    use std::thread;

    use hex_adapters::clock::SystemClock;
    use hex_adapters::intake::SqliteIntakeStore;
    use hex_application::{DocumentStore, PendingIntakeRow};
    use hex_domain::{
        Category, EventId, IntakeFailure, IntakeId, IntakeState, OccurredAt, PartPosition, RunId,
        Uid, UidValidity,
    };

    use super::*;

    const BOUND: Duration = Duration::from_secs(2);
    const PDF: &[u8] = b"Content-Type: application/pdf\r\n\r\n%PDF-test";
    const RETENTION: Duration = Duration::from_secs(90 * 86_400);

    struct Work<H, P, L, R> {
        last: H,
        scan: P,
        load: L,
        finish: R,
    }

    impl<H, P, L, R> IntakeWork for Work<H, P, L, R>
    where
        H: Fn() -> Result<i64, LedgerError>,
        P: Fn(i64) -> Result<Option<PendingIntakeRow>, LedgerError>,
        L: Fn(IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError>,
        R: Fn(IntakeId, RunId),
    {
        fn last_pending(&self) -> Result<i64, LedgerError> {
            (self.last)()
        }

        fn next_pending(&self, after: i64) -> Result<Option<PendingIntakeRow>, LedgerError> {
            (self.scan)(after)
        }

        fn load_pending(&self, id: IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError> {
            (self.load)(id)
        }

        fn hand_off(&self, _: &hex_domain::DocumentReceived) -> Result<(), LedgerError> {
            Ok(())
        }

        fn record_extracted(&self, id: IntakeId, run: RunId) -> Result<(), LedgerError> {
            (self.finish)(id, run);
            Ok(())
        }

        fn record_failed(
            &self,
            _: IntakeId,
            _: RunId,
            cause: IntakeFailure,
        ) -> Result<(), LedgerError> {
            panic!("unexpected terminal failure: {cause}")
        }
    }

    fn state() -> tempfile::TempDir {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn assert_acceptance_does_not_wait_for_extraction(wake: SyncSender<()>) {
        let dir = state();
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let source = MailSource::new("hex", "example.test", 993);
        let accepted = IntakeAccepted {
            id: EventId::generate(),
            intake: IntakeId::derive(PDF),
            run: RunId::generate(),
            delivery: MailDelivery {
                validity: UidValidity::new(1).unwrap(),
                uid: Uid::new(1).unwrap(),
            },
            category: Category::Er,
            at: OccurredAt::from_unix_millis(1),
        };
        let (returned, result) = channel();
        let thread_source = source.clone();
        thread::spawn(move || {
            let result = WakeOnAcceptance {
                store: &store,
                wake,
            }
            .accept(&thread_source, &accepted, PDF);
            drop(store);
            let _ = returned.send(result);
        });
        assert_eq!(
            result.recv_timeout(BOUND).unwrap().unwrap(),
            Recorded::Accepted {
                intake: accepted.intake,
                run: accepted.run,
                category: accepted.category,
                repeat: false,
            }
        );
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let rows = store.intakes(&source).unwrap();
        let [row] = rows.as_slice() else {
            panic!("expected exactly one accepted Intake");
        };
        assert_eq!(row.id, accepted.intake);
        assert_eq!(row.state, IntakeState::Pending);
        assert_eq!(row.raw.as_deref(), Some(PDF));
    }

    #[test]
    fn fresh_acceptance_wakes_extraction_but_a_repeat_does_not() {
        let dir = state();
        let store = SqliteIntakeStore::open(dir.path()).unwrap();
        let source = MailSource::new("hex", "example.test", 993);
        let (wake, woken) = sync_channel(1);
        let intake = WakeOnAcceptance {
            store: &store,
            wake,
        };
        let mut accepted = IntakeAccepted {
            id: EventId::generate(),
            intake: IntakeId::derive(PDF),
            run: RunId::generate(),
            delivery: MailDelivery {
                validity: UidValidity::new(1).unwrap(),
                uid: Uid::new(1).unwrap(),
            },
            category: Category::Er,
            at: OccurredAt::from_unix_millis(1),
        };
        intake.accept(&source, &accepted, PDF).unwrap();
        assert_eq!(woken.try_recv(), Ok(()));

        accepted.id = EventId::generate();
        accepted.run = RunId::generate();
        accepted.delivery.uid = Uid::new(2).unwrap();
        intake.accept(&source, &accepted, PDF).unwrap();
        assert_eq!(woken.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
    }

    #[test]
    fn acceptance_commits_when_extraction_wake_queue_is_full() {
        let (wake, woken) = sync_channel(1);
        wake.try_send(()).unwrap();
        assert_acceptance_does_not_wait_for_extraction(wake);
        drop(woken);
    }

    #[test]
    fn acceptance_commits_when_extraction_wake_queue_is_disconnected() {
        let (wake, woken) = sync_channel(1);
        drop(woken);
        assert_acceptance_does_not_wait_for_extraction(wake);
    }

    #[test]
    fn timed_retry_survives_failed_scan_corrupt_row_and_repeated_intake_error() {
        let dir = state();
        let bad = IntakeId::derive(b"\r\nbad");
        let healthy = IntakeId::derive(b"\r\nhealthy");
        let attempt = RunId::generate();
        let (wake, woken) = sync_channel(1);
        let (done, completed) = channel();
        let result = thread::scope(|scope| {
            let path = dir.path();
            scope.spawn(move || {
                let pass = Cell::new(0);
                let failures = Cell::new(0);
                let work = Work {
                    last: || {
                        pass.set(pass.get() + 1);
                        match pass.get() {
                            1 => Err(LedgerError::InUse),
                            4 => Ok(3),
                            _ => Ok(2),
                        }
                    },
                    scan: |after| match (pass.get(), after) {
                        (1, _) => panic!("scanned after the high-water mark failed"),
                        (2, 0) => Err(LedgerError::InUse),
                        (3 | 4, 0) => Ok(Some((1, Err(LedgerError::Corrupt("intake id"))))),
                        (3 | 4, 1) => Ok(Some((2, Ok(bad)))),
                        (4, 2) => Ok(Some((3, Ok(healthy)))),
                        _ => Ok(None),
                    },
                    load: |id| {
                        if id == bad {
                            failures.set(failures.get() + 1);
                            return Err(LedgerError::InUse);
                        }
                        Ok(Some((attempt, PDF.to_vec())))
                    },
                    finish: |id, run| done.send((id, run, failures.get())).unwrap(),
                };
                run(
                    path,
                    &work,
                    woken,
                    &Stop::new(),
                    Duration::from_millis(5),
                    &SystemClock,
                    RETENTION,
                );
            });
            let result = completed.recv_timeout(BOUND);
            drop(wake);
            result
        });
        assert_eq!(result.unwrap(), (healthy, attempt, 2));
    }

    #[test]
    fn new_arrivals_do_not_extend_the_pass_or_starve_retries() {
        let dir = state();
        let stop = Stop::new();
        let ids = [b"\r\n1", b"\r\n2", b"\r\n3", b"\r\n4"].map(|raw| IntakeId::derive(raw));
        let attempt = RunId::generate();
        let newest = Cell::new(2);
        let attempts = std::cell::RefCell::new(Vec::new());
        let (wake, woken) = sync_channel(1);
        let work = Work {
            last: || Ok(newest.get()),
            scan: |after: i64| {
                let position = if after == 0 {
                    1
                } else {
                    (after + 1).max(newest.get())
                };
                Ok((position <= newest.get()).then(|| (position, Ok(ids[position as usize - 1]))))
            },
            load: |id| {
                attempts.borrow_mut().push(id);
                if id == ids[0] {
                    Err(LedgerError::InUse)
                } else {
                    Ok(Some((attempt, PDF.to_vec())))
                }
            },
            finish: |id, _| {
                if id == ids[3] {
                    stop.trigger();
                } else {
                    newest.set(newest.get() + 1);
                    let _ = wake.try_send(());
                }
            },
        };
        run(
            dir.path(),
            &work,
            woken,
            &stop,
            BOUND,
            &SystemClock,
            RETENTION,
        );
        let [bad, first, second, third] = ids;
        assert_eq!(attempts.into_inner(), [bad, first, bad, second, bad, third]);
    }

    #[test]
    fn retry_timeout_counts_time_spent_in_the_pass() {
        let dir = state();
        let stop = Stop::new();
        let id = IntakeId::derive(b"\r\nserver extraction fixture");
        let retry = Duration::from_secs(1);
        let (_wake, woken) = sync_channel(1);
        let (_held, hold) = channel::<()>();
        let ended = Cell::new(None::<Instant>);
        let gap = Cell::new(None);
        let work = Work {
            last: || Ok(1),
            scan: |after| Ok((after == 0).then_some((1, Ok(id)))),
            load: |_| {
                if let Some(ended) = ended.get() {
                    gap.set(Some(ended.elapsed()));
                    stop.trigger();
                } else {
                    assert_eq!(hold.recv_timeout(retry), Err(RecvTimeoutError::Timeout));
                    ended.set(Some(Instant::now()));
                }
                Err(LedgerError::InUse)
            },
            finish: |_, _| unreachable!(),
        };
        run(
            dir.path(),
            &work,
            woken,
            &stop,
            retry,
            &SystemClock,
            RETENTION,
        );
        let gap = gap.get().unwrap();
        assert!(gap < retry.mul_f32(0.75), "second attempt waited {gap:?}");
    }

    #[test]
    fn timed_retry_reopens_an_unavailable_document_store_without_a_wake() {
        const CHILD_STATE: &str = "HEX_TEST_DOCUMENT_RETRY_STATE";
        const CHILD_INTAKE: &str = "HEX_TEST_DOCUMENT_RETRY_INTAKE";
        if let Some(state) = std::env::var_os(CHILD_STATE) {
            let intake = std::env::var(CHILD_INTAKE).unwrap().parse().unwrap();
            let attempt = RunId::generate();
            let stop = Stop::new();
            let (_wake, woken) = sync_channel(1);
            let work = Work {
                last: || Ok(1),
                scan: |after| Ok((after == 0).then_some((1, Ok(intake)))),
                load: |_| Ok(Some((attempt, PDF.to_vec()))),
                finish: |id, run| {
                    assert_eq!((id, run), (intake, attempt));
                    stop.trigger();
                },
            };
            run(
                state.as_ref(),
                &work,
                woken,
                &stop,
                Duration::from_millis(5),
                &SystemClock,
                RETENTION,
            );
            assert!(
                stop.is_stopped(),
                "worker exited without recording extraction"
            );
            return;
        }

        // A broken retry can leave the child blocked even when the parent panics.
        struct Running(Child);
        impl Drop for Running {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let dir = state();
        let unavailable = dir.path().join(hex_adapters::documents::FILE);
        fs::create_dir(&unavailable).unwrap();
        let intake = IntakeId::derive(b"\r\nserver extraction fixture");
        let stderr = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let mut child = Running(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "extraction::tests::timed_retry_reopens_an_unavailable_document_store_without_a_wake",
                    "--nocapture",
                ])
                .env(CHILD_STATE, dir.path())
                .env(CHILD_INTAKE, intake.to_string())
                .stdout(Stdio::null())
                .stderr(stderr.reopen().unwrap())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + BOUND;
        loop {
            let log = fs::read_to_string(stderr.path()).unwrap();
            if log.contains("hex-server: cannot open Document store; extraction stays pending:") {
                break;
            }
            assert!(child.0.try_wait().unwrap().is_none(), "child exited: {log}");
            assert!(
                Instant::now() < deadline,
                "no failed Document store open: {log}"
            );
            thread::sleep(Duration::from_millis(5));
        }
        fs::remove_dir(unavailable).unwrap();
        let deadline = Instant::now() + BOUND;
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "worker did not finish without a wake"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert!(
            status.success(),
            "worker exited with {status}: {}",
            fs::read_to_string(stderr.path()).unwrap()
        );

        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        let id = DocumentId::derive(intake, PartPosition::new(0));
        assert_eq!(
            store.get(id).unwrap().unwrap().document.bytes,
            b"%PDF-test".as_slice()
        );
    }

    struct MovingClock(Cell<u64>);
    impl hex_application::Clock for MovingClock {
        fn now(&self) -> OccurredAt {
            OccurredAt::from_unix_millis(self.0.get())
        }
    }

    fn seed_pdf(state: &Path, at: OccurredAt) -> DocumentId {
        let id = DocumentId::derive(IntakeId::derive(b"seeded PDF"), PartPosition::new(0));
        let store = SqliteDocumentStore::open(state).unwrap();
        store
            .put(
                id,
                &hex_application::Document {
                    kind: hex_domain::DocumentType::Pdf,
                    name: None,
                    bytes: PDF.into(),
                },
                at,
            )
            .unwrap();
        id
    }

    #[test]
    fn stop_during_cleanup_skips_the_pending_scan() {
        struct StopOnCleanup<'a>(&'a Stop, Cell<u32>);

        impl Clock for StopOnCleanup<'_> {
            fn now(&self) -> OccurredAt {
                let reads = self.1.get() + 1;
                self.1.set(reads);
                if reads == 2 {
                    self.0.trigger();
                }
                OccurredAt::from_unix_millis(86_400_042)
            }
        }

        let dir = state();
        let stop = Stop::new();
        let clock = StopOnCleanup(&stop, Cell::new(0));
        let at = OccurredAt::from_unix_millis(42);
        let id = seed_pdf(dir.path(), at);
        let (_wake, woken) = sync_channel(1);
        let work = Work {
            last: || panic!("scanned pending Intakes after stop during cleanup"),
            scan: |_| unreachable!(),
            load: |_| unreachable!(),
            finish: |_, _| unreachable!(),
        };
        run(
            dir.path(),
            &work,
            woken,
            &stop,
            BOUND,
            &clock,
            Duration::from_secs(86_400),
        );

        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        assert!(matches!(store.get(id),
            Err(hex_application::DocumentReadError::Expired(e)) if e.document == id && e.stored_at == at));
    }

    #[test]
    fn the_store_is_published_only_after_the_startup_cleanup() {
        struct BeforeCleanup<'a>(&'a Documents<'a>);

        impl Clock for BeforeCleanup<'_> {
            fn now(&self) -> OccurredAt {
                assert!(
                    self.0.store.get().is_none(),
                    "Forwarding could read Documents before the cleanup"
                );
                OccurredAt::from_unix_millis(86_400_042)
            }
        }

        let dir = state();
        let at = OccurredAt::from_unix_millis(42);
        let id = seed_pdf(dir.path(), at);
        let documents = Documents {
            state: dir.path(),
            store: OnceLock::new(),
        };
        let clock = BeforeCleanup(&documents);
        let stop = Stop::new();
        let work = Work {
            last: || {
                let store = documents.store.get().expect("published after the cleanup");
                assert!(
                    matches!(store.get(id), Err(DocumentReadError::Expired(e)) if e.stored_at == at)
                );
                stop.trigger();
                Ok(0)
            },
            scan: |_| unreachable!(),
            load: |_| unreachable!(),
            finish: |_, _| unreachable!(),
        };
        let (_wake, woken) = sync_channel(1);
        super::run(
            (&documents, &[]),
            &work,
            woken,
            &stop,
            BOUND,
            &clock,
            Duration::from_secs(86_400),
        );
        assert!(stop.is_stopped());
    }

    #[test]
    fn cleanup_runs_on_a_utc_midnight_crossing_of_one_millisecond() {
        let dir = state();
        let stop = Stop::new();
        let day = Duration::from_secs(86_400);
        let clock = MovingClock(Cell::new(172_799_999));
        let at = OccurredAt::from_unix_millis(86_400_000);
        let id = seed_pdf(dir.path(), at);

        let (wake, woken) = sync_channel(1);
        let work = Work {
            last: || {
                if clock.0.replace(172_800_000) == 172_799_999 {
                    wake.try_send(()).unwrap();
                } else {
                    stop.trigger();
                }
                Err(LedgerError::InUse)
            },
            scan: |_| unreachable!(),
            load: |_| unreachable!(),
            finish: |_, _| unreachable!(),
        };
        run(dir.path(), &work, woken, &stop, BOUND, &clock, day);

        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        assert!(matches!(store.get(id),
            Err(hex_application::DocumentReadError::Expired(e)) if e.document == id && e.stored_at == at));
    }

    #[test]
    fn a_successful_cleanup_is_not_repeated_on_the_same_utc_day() {
        let dir = state();
        let stop = Stop::new();
        let clock = MovingClock(Cell::new(172_800_000));
        let id = seed_pdf(dir.path(), OccurredAt::from_unix_millis(86_400_001));

        let (wake, woken) = sync_channel(1);
        let work = Work {
            last: || {
                if clock.0.replace(172_800_001) == 172_800_000 {
                    wake.try_send(()).unwrap();
                } else {
                    stop.trigger();
                }
                Ok(0)
            },
            scan: |_| unreachable!(),
            load: |_| unreachable!(),
            finish: |_, _| unreachable!(),
        };
        run(
            dir.path(),
            &work,
            woken,
            &stop,
            BOUND,
            &clock,
            Duration::from_secs(86_400),
        );

        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        assert_eq!(store.get(id).unwrap().unwrap().document.bytes, PDF);
    }

    #[test]
    fn failed_cleanup_does_not_stop_extraction_and_retries_the_same_day() {
        assert_cleanup_retried(false);
    }

    #[test]
    fn failed_cleanup_retries_after_the_clock_returns_to_the_last_successful_day() {
        assert_cleanup_retried(true);
    }

    fn assert_cleanup_retried(rewind: bool) {
        let dir = state();
        let stop = Stop::new();
        let clock = MovingClock(Cell::new(if rewind { 172_800_000 } else { 172_800_001 }));
        let pending = IntakeId::derive(PDF);
        let attempt = RunId::generate();
        let fresh = DocumentId::derive(pending, PartPosition::new(0));
        let at = OccurredAt::from_unix_millis(86_400_001);
        let expired = seed_pdf(dir.path(), at);
        // Reject cleanup until extraction has written a second Document.
        let db =
            rusqlite::Connection::open(dir.path().join(hex_adapters::documents::FILE)).unwrap();
        db.execute_batch(
            "CREATE TRIGGER refuse_cleanup BEFORE INSERT ON documents
             WHEN NEW.bytes IS NULL AND NOT EXISTS (SELECT 1 FROM documents)
             BEGIN SELECT RAISE(ABORT, 'private fixture'); END;",
        )
        .unwrap();
        drop(db);

        let (wake, woken) = sync_channel(1);
        let pass = Cell::new(0);
        let extraction_pass = if rewind { 2 } else { 1 };
        let extracted = Cell::new(false);
        let work = Work {
            last: || {
                pass.set(pass.get() + 1);
                match pass.get() {
                    1 if rewind => {
                        clock.0.set(259_200_000);
                        wake.try_send(()).unwrap();
                        Ok(0)
                    }
                    n if n == extraction_pass => Ok(1),
                    _ => {
                        stop.trigger();
                        Ok(0)
                    }
                }
            },
            scan: |after| Ok((after == 0).then_some((1, Ok(pending)))),
            load: |_| Ok(Some((attempt, PDF.to_vec()))),
            finish: |id, run| {
                assert_eq!((id, run), (pending, attempt));
                extracted.set(true);
                if rewind {
                    clock.0.set(172_800_001);
                }
                wake.try_send(()).unwrap();
            },
        };
        run(
            dir.path(),
            &work,
            woken,
            &stop,
            BOUND,
            &clock,
            Duration::from_secs(86_400),
        );

        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        assert!(extracted.get(), "extraction did not finish in its pass");
        assert!(
            matches!(store.get(expired), Err(hex_application::DocumentReadError::Expired(e)) if e.stored_at == at)
        );
        assert_eq!(
            store.get(fresh).unwrap().unwrap().document.bytes,
            b"%PDF-test".as_slice()
        );
    }

    #[test]
    fn stop_during_a_scan_step_starts_no_extraction_or_further_step() {
        let dir = state();
        let stop = Stop::new();
        let stepped = Cell::new(false);
        let work = Work {
            last: || Ok(1),
            scan: |after| {
                assert_eq!(after, 0);
                assert!(!stepped.replace(true));
                stop.trigger();
                Ok(Some((
                    1,
                    Ok(IntakeId::derive(b"\r\nserver extraction fixture")),
                )))
            },
            load: |_| panic!("started an Intake after Stop"),
            finish: |_, _| unreachable!(),
        };
        let (_wake, woken) = sync_channel(1);
        run(
            dir.path(),
            &work,
            woken,
            &stop,
            BOUND,
            &SystemClock,
            RETENTION,
        );
        assert!(stepped.get());
    }

    #[test]
    fn stop_during_one_intake_does_not_start_the_next() {
        let dir = state();
        let first = IntakeId::derive(b"\r\nserver extraction fixture");
        let attempt = RunId::generate();
        let (wake, woken) = sync_channel(1);
        let (done, completed) = channel();
        thread::scope(|scope| {
            let path = dir.path();
            scope.spawn(move || {
                let stop = Stop::new();
                let recorded = Cell::new(None);
                let work = Work {
                    last: || Ok(2),
                    scan: |after| {
                        assert_eq!(after, 0, "started a second step after Stop");
                        Ok(Some((1, Ok(first))))
                    },
                    load: |id| {
                        assert_eq!(id, first, "started a second Intake after Stop");
                        stop.trigger();
                        Ok(Some((attempt, PDF.to_vec())))
                    },
                    finish: |id, run| recorded.set(Some((id, run))),
                };
                run(
                    path,
                    &work,
                    woken,
                    &stop,
                    Duration::from_millis(5),
                    &SystemClock,
                    RETENTION,
                );
                done.send(recorded.get()).unwrap();
            });
            let result = completed.recv_timeout(BOUND);
            drop(wake);
            assert_eq!(result.unwrap(), Some((first, attempt)));
        });
    }
}
