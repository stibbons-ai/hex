//! hex service: the composition root. Selects the concrete services, then serves the local
//! control socket, and accepts and processes mail if configured, until SIGINT or SIGTERM.

mod extraction;
mod mail;

use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread;

use hex_adapters::clock::SystemClock;
use hex_adapters::config::{self, Settings};
use hex_adapters::control::Endpoint;
use hex_adapters::diagnose;
use hex_adapters::imap::{ImapMailbox, Stop};
use hex_adapters::intake::SqliteIntakeStore;
use hex_adapters::signal::ShutdownSignal;
use hex_application::{
    AcceptMail, Clock, DispatchAborted, DispatchPending, Dispatched, FailedPage, LedgerError,
    OperationLedger, Perform, PerformFailed, RecoverRuns, Recovery, RegisterOperation,
    ReportStatus, Retry, RunView, StartFailed, StartOperation, Started, Unrecorded,
};
use hex_domain::{OperationId, OperationName, RunId};

/// Durable operations: started, inspected and retried over the control socket and dispatched
/// on a worker thread, first every run left pending by an earlier process. `Sync` because the
/// control connections and the worker share them.
pub struct Operations<'a> {
    pub ledger: &'a (dyn OperationLedger + Sync),
    pub perform: &'a (dyn Perform + Sync),
    pub clock: &'a (dyn Clock + Sync),
}

/// Runs the service with the settings at `config_path` until SIGINT or SIGTERM.
pub fn run(config_path: &Path, operations: Option<Operations<'_>>) -> ExitCode {
    let settings = match config::load(config_path) {
        Ok(settings) => settings,
        Err(e) => {
            diagnose!("hex-server: config {}: {e}", config_path.display());
            return ExitCode::FAILURE;
        }
    };
    match serve(&settings, operations) {
        Ok(()) => {
            diagnose!("hex-server: stopped");
            ExitCode::SUCCESS
        }
        Err(()) => ExitCode::FAILURE,
    }
}

fn serve(settings: &Settings, operations: Option<Operations<'_>>) -> Result<(), ()> {
    let socket = settings.socket.as_path().display();
    // Before binding, so a signal as soon as the socket exists still shuts down cleanly.
    let shutdown = ShutdownSignal::install()
        .map_err(|e| diagnose!("hex-server: cannot install signal handlers: {e}"))?;
    // Set up before binding, so a mailbox that cannot work stops startup.
    let stop = Stop::new();
    let mail = match &settings.mailbox {
        Some(mailbox) => {
            let state = settings
                .state
                .as_ref()
                .expect("settings require state with a mailbox");
            let store = SqliteIntakeStore::open(state)
                .map_err(|e| diagnose!("hex-server: cannot open Intake store: {e}"))?;
            let imap = ImapMailbox::new(mailbox, &stop)
                .map_err(|e| diagnose!("hex-server: mailbox: {e}"))?;
            Some((store, imap, mailbox, state))
        }
        None => None,
    };
    let endpoint = Endpoint::bind(&settings.socket)
        .map_err(|e| diagnose!("hex-server: control socket {socket}: {e}"))?;
    let status = ReportStatus::start();
    diagnose!("hex-server: serving status on {socket}");
    let served = thread::scope(|scope| {
        let mut wake_extraction = None;
        if let Some((store, imap, settings, state)) = &mail {
            let (wake, woken) = mpsc::sync_channel(1);
            let stop = &stop;
            scope.spawn(move || extraction::run(state, store, woken, stop, extraction::RETRY));
            let acceptance_wake = wake.clone();
            wake_extraction = Some(wake);
            diagnose!("hex-server: accepting mail from INBOX");
            scope.spawn(move || {
                let intake = extraction::WakeOnAcceptance {
                    store,
                    wake: acceptance_wake,
                };
                let source = imap.source();
                let accept = AcceptMail::new(
                    &intake,
                    &SystemClock,
                    &source,
                    settings.category,
                    settings.max_bytes,
                );
                mail::watch(imap, &accept, stop);
            });
        }
        let served = match operations {
            None => endpoint.serve(&status, None, None, &shutdown),
            Some(operations) => {
                // One pending wake-up suffices: each pass reads every pending run.
                let (wake, woken) = mpsc::sync_channel(1);
                scope.spawn(move || {
                    let dispatch = DispatchPending::new(
                        operations.ledger,
                        operations.perform,
                        operations.clock,
                    );
                    // Recovery is the first pass; it ends once the last wake handle is gone.
                    loop {
                        report(dispatch.dispatch());
                        if woken.recv().is_err() {
                            break;
                        }
                    }
                });
                let waking = Waking {
                    operations: &operations,
                    wake,
                };
                endpoint.serve(&status, Some(&waking), Some(&waking), &shutdown)
            }
        };
        stop.trigger();
        if let Some(wake) = wake_extraction {
            let _ = wake.try_send(());
        }
        served
    });
    drop(endpoint);
    served.map_err(|e| diagnose!("hex-server: control socket {socket} failed: {e}"))
}

/// Logs every failure of a dispatch pass once.
fn report(pass: Result<Dispatched, DispatchAborted>) {
    let (done, aborted) = match pass {
        Ok(done) => (done, None),
        Err(DispatchAborted {
            done,
            unrecorded,
            cause,
        }) => (done, Some((unrecorded, cause))),
    };
    for (run, e) in done.failed {
        match e {
            PerformFailed::Transient => {
                diagnose!("hex-server: {run} failed transiently, pending under a new run");
            }
            PerformFailed::Terminal(cause) => {
                diagnose!("hex-server: {run} failed: {cause}; it stays failed until retried");
            }
        }
    }
    match aborted {
        None => {}
        Some((None, cause)) => diagnose!("hex-server: dispatch failed: {cause}"),
        Some((
            Some(Unrecorded {
                run,
                effect: Ok(()),
            }),
            cause,
        )) => {
            diagnose!("hex-server: {run} succeeded, but stays pending under the same run: {cause}");
        }
        Some((
            Some(Unrecorded {
                run,
                effect: Err(e),
            }),
            cause,
        )) => {
            diagnose!(
                "hex-server: {run} failed, and stays pending under the same run: {e}; {cause}"
            );
        }
    }
}

/// Registers an operation or retries a failed run, then wakes the worker to dispatch it.
struct Waking<'a> {
    operations: &'a Operations<'a>,
    wake: SyncSender<()>,
}

impl Waking<'_> {
    fn recovery(&self) -> Recovery<'_> {
        Recovery::new(self.operations.ledger, self.operations.clock)
    }

    /// Wakes the worker for `operation`'s accepted run.
    fn wake(&self, operation: OperationId) -> Result<(), StartFailed> {
        match self.wake.try_send(()) {
            // Full means a wake-up is already pending.
            Ok(()) | Err(TrySendError::Full(())) => Ok(()),
            // The worker is gone (it panicked): the run stays accepted, for a restart.
            Err(TrySendError::Disconnected(())) => Err(StartFailed::NotDispatching { operation }),
        }
    }
}

impl StartOperation for Waking<'_> {
    fn start(&self, name: &OperationName) -> Result<Started, StartFailed> {
        let started =
            RegisterOperation::new(self.operations.ledger, self.operations.clock).start(name)?;
        self.wake(started.operation)?;
        Ok(started)
    }
}

impl RecoverRuns for Waking<'_> {
    fn failed(&self, after: Option<RunId>) -> Result<FailedPage, LedgerError> {
        self.recovery().failed(after)
    }

    fn inspect(&self, run: RunId) -> Result<Option<RunView>, LedgerError> {
        self.recovery().inspect(run)
    }

    fn retry(&self, failed: RunId) -> Result<Retry, StartFailed> {
        let retry = self.recovery().retry(failed)?;
        // A repeat wakes too, so it reports a stopped dispatcher like the first request did.
        if let Retry::Accepted { operation, .. } | Retry::AlreadyRetried { operation, .. } = retry {
            self.wake(operation)?;
        }
        Ok(retry)
    }
}

#[cfg(test)]
mod tests {
    use hex_adapters::clock::SystemClock;
    use hex_adapters::ledger::SqliteLedger;
    use hex_application::PendingRun;

    use super::*;

    struct Unused;

    impl Perform for Unused {
        fn perform(&self, _: &PendingRun) -> Result<(), PerformFailed> {
            unreachable!("no worker runs")
        }
    }

    #[test]
    fn a_start_without_a_worker_is_refused_but_stays_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = SqliteLedger::open(&dir.path().join("hex.sqlite")).unwrap();
        let operations = Operations {
            ledger: &ledger,
            perform: &Unused,
            clock: &SystemClock,
        };
        let (wake, woken) = mpsc::sync_channel(1);
        let starts = Waking {
            operations: &operations,
            wake,
        };
        let name = |text| OperationName::parse(text).unwrap();

        // The second start finds a wake-up already pending: both are accepted, one wake-up.
        starts.start(&name("alpha")).unwrap();
        starts.start(&name("bravo")).unwrap();
        assert_eq!(woken.try_recv(), Ok(()));
        assert!(woken.try_recv().is_err());

        drop(woken);
        let charlie = OperationId::derive(&name("charlie"));
        match starts.start(&name("charlie")) {
            Err(e @ StartFailed::NotDispatching { operation }) if operation == charlie => {
                assert_eq!(
                    e.to_string(),
                    format!(
                        "{charlie} is accepted, but the dispatcher stopped; it runs after a restart"
                    )
                );
            }
            other => panic!("{other:?}"),
        }
        let pending: Vec<String> = ledger
            .pending()
            .unwrap()
            .into_iter()
            .map(|run| run.name.to_string())
            .collect();
        assert_eq!(pending, ["alpha", "bravo", "charlie"]);
    }

    #[test]
    fn a_retry_without_a_worker_is_refused_but_stays_accepted_once() {
        use hex_domain::{EventId, FailureCause, OperationFailed};

        let dir = tempfile::tempdir().unwrap();
        let ledger = SqliteLedger::open(&dir.path().join("hex.sqlite")).unwrap();
        let operations = Operations {
            ledger: &ledger,
            perform: &Unused,
            clock: &SystemClock,
        };
        let (wake, woken) = mpsc::sync_channel(1);
        drop(woken);
        let recovery = Waking {
            operations: &operations,
            wake,
        };
        let name = OperationName::parse("alpha").unwrap();
        let operation = OperationId::derive(&name);
        assert!(matches!(
            recovery.start(&name),
            Err(StartFailed::NotDispatching { .. })
        ));
        let [failed] = &ledger.pending().unwrap()[..] else {
            panic!("one pending run");
        };
        ledger
            .record_failure(&OperationFailed {
                id: EventId::generate(),
                operation,
                run: failed.run,
                cause: FailureCause::Rejected,
                at: SystemClock.now(),
            })
            .unwrap();

        match recovery.retry(failed.run) {
            Err(StartFailed::NotDispatching { operation: o }) if o == operation => {}
            other => panic!("{other:?}"),
        }
        let [next] = &ledger.pending().unwrap()[..] else {
            panic!("one pending run");
        };
        assert_ne!(next.run, failed.run);
        // Repeating it finds the committed retry instead of making another, and still reports
        // that nothing dispatches it.
        match recovery.retry(failed.run) {
            Err(StartFailed::NotDispatching { operation: o }) if o == operation => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(ledger.pending().unwrap(), std::slice::from_ref(next));

        // With a worker again (as after a restart), the repeat returns the original receipt
        // and wakes it.
        let (wake, woken) = mpsc::sync_channel(1);
        let recovery = Waking {
            operations: &operations,
            wake,
        };
        assert_eq!(
            recovery.retry(failed.run).unwrap(),
            Retry::AlreadyRetried {
                operation,
                run: next.run
            }
        );
        assert_eq!(woken.try_recv(), Ok(()));
        assert_eq!(ledger.pending().unwrap(), std::slice::from_ref(next));
    }
}
