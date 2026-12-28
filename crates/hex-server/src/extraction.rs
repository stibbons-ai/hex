//! Runs extraction independently of the mailbox connection and the control socket.

use std::fmt::{self, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use hex_adapters::clock::SystemClock;
use hex_adapters::diagnose;
use hex_adapters::documents::SqliteDocumentStore;
use hex_adapters::imap::Stop;
use hex_adapters::mime::MimeEmail;
use hex_application::{
    ExtractDocuments, Extraction, IntakeStore, IntakeWork, LedgerError, Recorded,
};
use hex_domain::{AcceptanceFailed, DocumentId, IntakeAccepted, MailDelivery, MailSource};

pub(crate) const RETRY: Duration = Duration::from_secs(5 * 60);

pub(crate) fn run(
    state: &Path,
    intakes: &dyn IntakeWork,
    woken: Receiver<()>,
    stop: &Stop,
    retry: Duration,
) {
    let reader = MimeEmail::default();
    let mut documents = None;
    while !stop.is_stopped() {
        if documents.is_none() {
            match SqliteDocumentStore::open(state) {
                Ok(store) => documents = Some(store),
                Err(error) => diagnose!(
                    "hex-server: cannot open Document store; extraction stays pending: {error}"
                ),
            }
        }
        if let Some(store) = &documents {
            let extract = ExtractDocuments::new(intakes, &reader, store, &SystemClock);
            let mut after = 0;
            while !stop.is_stopped() {
                let (position, row) = match intakes.next_pending(after) {
                    Ok(Some(row)) => row,
                    Ok(None) => break,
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
                match extract.extract(id) {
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
        if !stop.is_stopped() && woken.recv_timeout(retry) == Err(RecvTimeoutError::Disconnected) {
            return;
        }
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
        if matches!(recorded, Recorded::Accepted { .. }) {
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
    use std::cell::Cell;
    use std::ffi::CString;
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc::{channel, sync_channel};
    use std::thread;

    use hex_application::{DocumentStore, PendingIntakeRow};
    use hex_domain::{IntakeFailure, IntakeId, PartPosition, RunId};

    use super::*;

    const BOUND: Duration = Duration::from_secs(2);
    const PDF: &[u8] = b"Content-Type: application/pdf\r\n\r\n%PDF-test";

    struct Work<P, L, R> {
        scan: P,
        load: L,
        finish: R,
    }

    impl<P, L, R> IntakeWork for Work<P, L, R>
    where
        P: Fn(i64) -> Result<Option<PendingIntakeRow>, LedgerError>,
        L: Fn(IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError>,
        R: Fn(IntakeId, RunId),
    {
        fn next_pending(&self, after: i64) -> Result<Option<PendingIntakeRow>, LedgerError> {
            (self.scan)(after)
        }

        fn load_pending(&self, id: IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError> {
            (self.load)(id)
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

    #[test]
    fn timed_retry_survives_failed_scan_corrupt_row_and_repeated_intake_error() {
        let dir = state();
        let bad = IntakeId::generate();
        let healthy = IntakeId::generate();
        let attempt = RunId::generate();
        let (wake, woken) = sync_channel(1);
        let (done, completed) = channel();
        let result = thread::scope(|scope| {
            let path = dir.path();
            scope.spawn(move || {
                let scan = Cell::new(0);
                let failures = Cell::new(0);
                let work = Work {
                    scan: |after| {
                        if after == 0 {
                            scan.set(scan.get() + 1);
                        }
                        match (scan.get(), after) {
                            (1, 0) => Err(LedgerError::InUse),
                            (2 | 3, 0) => Ok(Some((1, Err(LedgerError::Corrupt("intake id"))))),
                            (2 | 3, 1) => Ok(Some((2, Ok(bad)))),
                            (3, 2) => Ok(Some((3, Ok(healthy)))),
                            _ => Ok(None),
                        }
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
                run(path, &work, woken, &Stop::new(), Duration::from_millis(5));
            });
            let result = completed.recv_timeout(BOUND);
            drop(wake);
            result
        });
        assert_eq!(result.unwrap(), (healthy, attempt, 2));
    }

    #[test]
    fn timed_retry_reopens_an_unavailable_document_store_without_a_wake() {
        let dir = state();
        let fifo = dir.path().join(hex_adapters::documents::FILE);
        let path = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: path is a NUL-terminated string valid for the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let (observed, attempted) = channel();
        let read_end = fifo.clone();
        thread::spawn(move || {
            // The read-open pairs with the worker's write-open; EOF means it closed the FIFO.
            let result = fs::File::open(read_end).and_then(|mut file| file.read(&mut [0]));
            let _ = observed.send(result);
        });
        let intake = IntakeId::generate();
        let attempt = RunId::generate();
        let (wake, woken) = sync_channel(1);
        let (done, completed) = channel();
        let result = thread::scope(|scope| {
            let path = dir.path();
            scope.spawn(move || {
                let pending = Cell::new(true);
                let work = Work {
                    scan: |after| Ok((pending.get() && after == 0).then_some((1, Ok(intake)))),
                    load: |_| Ok(Some((attempt, PDF.to_vec()))),
                    finish: |id, run| {
                        pending.set(false);
                        done.send((id, run)).unwrap();
                    },
                };
                run(path, &work, woken, &Stop::new(), Duration::from_millis(5));
            });
            assert_eq!(attempted.recv_timeout(BOUND).unwrap().unwrap(), 0);
            fs::remove_file(fifo).unwrap();
            let result = completed.recv_timeout(BOUND);
            drop(wake);
            result
        });
        assert_eq!(result.unwrap(), (intake, attempt));
        let store = SqliteDocumentStore::open(dir.path()).unwrap();
        let id = DocumentId::derive(intake, PartPosition::new(0));
        assert_eq!(
            store.get(id).unwrap().unwrap().document.bytes,
            b"%PDF-test".as_slice()
        );
    }

    #[test]
    fn stop_during_a_scan_step_starts_no_extraction_or_further_step() {
        let dir = state();
        let stop = Stop::new();
        let stepped = Cell::new(false);
        let work = Work {
            scan: |after| {
                assert_eq!(after, 0);
                assert!(!stepped.replace(true));
                stop.trigger();
                Ok(Some((1, Ok(IntakeId::generate()))))
            },
            load: |_| panic!("started an Intake after Stop"),
            finish: |_, _| unreachable!(),
        };
        let (_wake, woken) = sync_channel(1);
        run(dir.path(), &work, woken, &stop, BOUND);
        assert!(stepped.get());
    }

    #[test]
    fn stop_during_one_intake_does_not_start_the_next() {
        let dir = state();
        let first = IntakeId::generate();
        let attempt = RunId::generate();
        let (wake, woken) = sync_channel(1);
        let (done, completed) = channel();
        thread::scope(|scope| {
            let path = dir.path();
            scope.spawn(move || {
                let stop = Stop::new();
                let recorded = Cell::new(None);
                let work = Work {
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
                run(path, &work, woken, &stop, Duration::from_millis(5));
                done.send(recorded.get()).unwrap();
            });
            let result = completed.recv_timeout(BOUND);
            drop(wake);
            assert_eq!(result.unwrap(), Some((first, attempt)));
        });
    }
}
