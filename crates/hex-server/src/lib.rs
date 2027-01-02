//! hex service: the composition root. Selects the concrete services, then serves the local
//! control socket and any configured mail intake, Document extraction and Slack assistant
//! until SIGINT or SIGTERM.

mod extraction;
mod forwarding;
mod mail;

use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

use hex_adapters::anthropic::Anthropic;
use hex_adapters::clock::SystemClock;
use hex_adapters::config::{self, AssistantSettings, MailboxSettings, Settings};
use hex_adapters::control::Endpoint;
use hex_adapters::conversations::SqliteConversationStore;
use hex_adapters::diagnose;
use hex_adapters::http::Tls;
use hex_adapters::imap::ImapMailbox;
use hex_adapters::intake::SqliteIntakeStore;
use hex_adapters::mail_transport::Stop;
use hex_adapters::secret::Secret;
use hex_adapters::signal::ShutdownSignal;
use hex_adapters::slack::{SlackSettings, SlackWeb, SocketMode};
use hex_adapters::smtp::Smtp;
use hex_application::{
    AcceptMail, AnswerChat, AnswerError, Answered, ChatRequest, Clock, DispatchAborted,
    DispatchPending, Dispatched, FailedPage, LedgerError, OperationLedger, Perform, PerformFailed,
    RecoverRuns, Recovery, RegisterOperation, ReportStatus, Retry, RunView, StartFailed,
    StartOperation, Started, Unrecorded,
};
use hex_domain::{ForwardingTarget, OperationId, OperationName, RunId};

/// Environment variables holding the assistant's credentials.
const SLACK_APP_TOKEN: &str = "HEX_SLACK_APP_TOKEN";
const SLACK_BOT_TOKEN: &str = "HEX_SLACK_BOT_TOKEN";
const ANTHROPIC_API_KEY: &str = "HEX_ANTHROPIC_API_KEY";
/// Admitted requests waiting for an answer; further ones are dropped until one is answered.
const QUEUE: usize = 16;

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
    // Read mailbox files before locking any store: closing an alias would release SQLite's locks.
    let stop = Stop::new();
    let mailbox = match &settings.mailbox {
        None => None,
        Some(mailbox) => match ImapMailbox::new(mailbox, &stop) {
            Ok(imap) => Some((mailbox, imap)),
            Err(e) => {
                diagnose!("hex-server: mailbox: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let mut smtp = Vec::new();
    if mailbox.is_some() {
        for target in ForwardingTarget::ALL {
            if let Some(config) = settings
                .forwarding
                .iter()
                .find(|config| config.target == target && config.enabled)
            {
                match Smtp::new(config, &stop) {
                    Ok(sender) => {
                        diagnose!("hex-server: Forwarding {target} enabled");
                        smtp.push(sender);
                    }
                    Err(error) => {
                        diagnose!(
                            "hex-server: Forwarding {target} unavailable until restart: {error}"
                        );
                    }
                }
            } else {
                diagnose!("hex-server: Forwarding {target} off");
            }
        }
    }
    let assistant = match &settings.assistant {
        None => None,
        Some(assistant) => match Assistant::compose(
            assistant,
            settings
                .state
                .as_deref()
                .expect("settings require state with Slack"),
        ) {
            Ok(assistant) => Some(assistant),
            Err(e) => {
                diagnose!("hex-server: assistant: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    match serve(
        &settings,
        &stop,
        mailbox,
        &smtp,
        assistant.as_ref(),
        operations,
    ) {
        Ok(()) => {
            diagnose!("hex-server: stopped");
            ExitCode::SUCCESS
        }
        Err(()) => ExitCode::FAILURE,
    }
}

/// The Slack assistant's services, composed before anything is served.
struct Assistant<'a> {
    slack_settings: &'a SlackSettings,
    app: Secret,
    tls: Option<Tls>,
    slack: SlackWeb,
    model: Anthropic,
    store: SqliteConversationStore,
}

impl<'a> Assistant<'a> {
    fn compose(
        settings: &'a AssistantSettings,
        state: &Path,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let app = Secret::from_env(SLACK_APP_TOKEN, "xapp-")?;
        let bot = Secret::from_env(SLACK_BOT_TOKEN, "xoxb-")?;
        let key = Secret::from_env(ANTHROPIC_API_KEY, "sk-ant-")?;
        // Only local verification peers use plain HTTP, so they need no trusted roots.
        let tls = if settings.slack.api.is_secure() || settings.model.api.is_secure() {
            Some(Tls::load()?)
        } else {
            None
        };
        Ok(Self {
            slack: SlackWeb::new(&settings.slack.api, bot, tls.as_ref()),
            model: Anthropic::new(&settings.model, key, tls.as_ref()),
            store: SqliteConversationStore::open(state)?,
            slack_settings: &settings.slack,
            app,
            tls,
        })
    }

    /// Receives Slack events on this thread until shutdown, queueing admitted requests.
    fn receive(&self, queue: SyncSender<ChatRequest>, shutdown: &ShutdownSignal) {
        let socket_mode = SocketMode {
            settings: self.slack_settings,
            app: &self.app,
            tls: self.tls.as_ref(),
            shutdown,
        };
        diagnose!("hex-server: slack: connecting over Socket Mode");
        socket_mode.run(&|request| match queue.try_send(request) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                diagnose!("hex-server: assistant: request dropped: {QUEUE} already waiting");
            }
            Err(TrySendError::Disconnected(_)) => {
                diagnose!("hex-server: assistant: request dropped: not answering");
            }
        });
    }

    /// Answers queued requests one at a time until the queue closes or shutdown.
    fn answer(&self, requests: Receiver<ChatRequest>, shutdown: &ShutdownSignal) {
        let answer = AnswerChat::new(&self.store, &self.model, &self.slack);
        while let Ok(request) = requests.recv() {
            if shutdown.wait(Duration::ZERO) {
                break;
            }
            match answer.answer(&request) {
                Some(answered) => report_answer(answered),
                None => diagnose!("hex-server: assistant: duplicate message ignored"),
            }
        }
    }
}

/// Logs what answering a request did, without its content.
fn report_answer(answered: Answered) {
    if let Some(e) = answered.typing_error {
        diagnose!("hex-server: assistant: typing indication failed: {e}");
    }
    match answered.answer {
        Ok(()) => {}
        Err(AnswerError::Store(e)) => {
            diagnose!("hex-server: assistant: conversation storage failed: {e}")
        }
        Err(AnswerError::Model(e)) => diagnose!("hex-server: assistant: no answer: {e}"),
    }
    match answered.reply {
        Ok(()) => diagnose!("hex-server: assistant: reply posted"),
        Err(e) => diagnose!("hex-server: assistant: reply not posted: {e}"),
    }
}

fn serve(
    settings: &Settings,
    stop: &Stop,
    mailbox: Option<(&MailboxSettings, ImapMailbox<'_>)>,
    smtp: &[Smtp<'_>],
    assistant: Option<&Assistant<'_>>,
    operations: Option<Operations<'_>>,
) -> Result<(), ()> {
    let socket = settings.socket.as_path().display();
    // Before binding, so a signal as soon as the socket exists still shuts down cleanly.
    let shutdown = ShutdownSignal::install()
        .map_err(|e| diagnose!("hex-server: cannot install signal handlers: {e}"))?;
    let mail = match mailbox {
        Some((mailbox, imap)) => {
            let state = settings
                .state
                .as_ref()
                .expect("settings require state with a mailbox");
            let store = SqliteIntakeStore::open(state)
                .map_err(|e| diagnose!("hex-server: cannot open Intake store: {e}"))?;
            let documents = extraction::Documents {
                state,
                store: OnceLock::new(),
            };
            Some((store, imap, mailbox, documents))
        }
        None => None,
    };
    let endpoint = Endpoint::bind(&settings.socket)
        .map_err(|e| diagnose!("hex-server: control socket {socket}: {e}"))?;
    let status = ReportStatus::start();
    diagnose!("hex-server: serving status on {socket}");
    let served = with_workers(stop, &shutdown, |scope, wake_extraction| {
        if let Some(assistant) = assistant {
            let (queue, requests) = mpsc::sync_channel(QUEUE);
            let shutdown = &shutdown;
            start_worker(scope, "Slack receiver", move || {
                assistant.receive(queue, shutdown)
            })?;
            start_worker(scope, "Slack answerer", move || {
                assistant.answer(requests, shutdown)
            })?;
        }
        if let Some((store, imap, mailbox, documents)) = &mail {
            let mut forward = Vec::new();
            for sender in smtp {
                let target = sender.target();
                let (wake, woken) = mpsc::sync_channel(1);
                start_worker(scope, target.as_str(), move || {
                    forwarding::run(
                        documents,
                        store,
                        sender,
                        target,
                        woken,
                        stop,
                        settings.document_retention,
                    );
                })?;
                forward.push(wake);
            }
            let (wake, woken) = mpsc::sync_channel(1);
            start_worker(scope, "Document extraction", move || {
                extraction::run(
                    (documents, &forward),
                    store,
                    woken,
                    stop,
                    extraction::RETRY,
                    &SystemClock,
                    settings.document_retention,
                );
            })?;
            let acceptance_wake = wake.clone();
            *wake_extraction = Some(wake);
            diagnose!("hex-server: accepting mail from INBOX");
            start_worker(scope, "mail watcher", move || {
                let intake = extraction::WakeOnAcceptance {
                    store,
                    wake: acceptance_wake,
                };
                let source = imap.source();
                let accept = AcceptMail::new(
                    &intake,
                    &SystemClock,
                    &source,
                    mailbox.category,
                    mailbox.max_bytes,
                );
                mail::watch(imap, &accept, stop);
            })?;
        }
        match operations {
            None => endpoint.serve(&status, None, None, &shutdown),
            Some(operations) => {
                // One pending wake-up suffices: each pass reads every pending run.
                let (wake, woken) = mpsc::sync_channel(1);
                start_worker(scope, "operations dispatcher", move || {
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
                })?;
                let waking = Waking {
                    operations: &operations,
                    wake,
                };
                endpoint.serve(&status, Some(&waking), Some(&waking), &shutdown)
            }
        }
        .map_err(ServeError::Control)
    });
    drop(endpoint);
    served.map_err(|error| match error {
        ServeError::Worker(name, e) => diagnose!("hex-server: cannot start {name} worker: {e}"),
        ServeError::Control(e) => diagnose!("hex-server: control socket {socket} failed: {e}"),
    })
}

enum ServeError {
    Worker(&'static str, io::Error),
    Control(io::Error),
}

fn start_worker<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    name: &'static str,
    run: impl FnOnce() + Send + 'scope,
) -> Result<(), ServeError> {
    thread::Builder::new()
        .spawn_scoped(scope, run)
        .map(|_| ())
        .map_err(|error| ServeError::Worker(name, error))
}

fn with_workers<'env>(
    stop: &Stop,
    shutdown: &ShutdownSignal,
    start_and_serve: impl for<'scope> FnOnce(
        &'scope thread::Scope<'scope, 'env>,
        &mut Option<SyncSender<()>>,
    ) -> Result<(), ServeError>,
) -> Result<(), ServeError> {
    thread::scope(|scope| {
        let mut wake_extraction = None;
        let served = start_and_serve(scope, &mut wake_extraction);
        // Keep this inside the scope, before joining even a partially started service.
        stop.trigger();
        shutdown.raise();
        if let Some(wake) = wake_extraction {
            let _ = wake.try_send(());
        }
        served
    })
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

    #[test]
    fn failed_worker_start_signals_shutdown_before_joining() {
        let (done, result) = mpsc::channel();
        thread::spawn(move || {
            let shutdown = ShutdownSignal::install().unwrap();
            let stop = Stop::new();
            let started = with_workers(&stop, &shutdown, |scope, _| {
                scope.spawn(|| assert!(shutdown.wait(Duration::from_secs(60))));
                Err(ServeError::Worker(
                    "next",
                    io::Error::from_raw_os_error(libc::EAGAIN),
                ))
            });
            done.send(started).unwrap();
        });
        assert!(matches!(
            result.recv_timeout(Duration::from_secs(2)).unwrap(),
            Err(ServeError::Worker("next", error)) if error.raw_os_error() == Some(libc::EAGAIN)
        ));
    }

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
