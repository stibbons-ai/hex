//! hex service: the composition root. Selects the concrete services, then serves the local
//! control socket and any configured mail intake, Document extraction and Slack assistant
//! until SIGINT or SIGTERM.

mod extraction;
mod mail;

use std::cell::Cell;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Condvar, Mutex, Once, PoisonError};
use std::thread;
use std::time::Duration;

use hex_adapters::anthropic::Anthropic;
use hex_adapters::clock::SystemClock;
use hex_adapters::config::{self, AssistantSettings, MailboxSettings, Settings};
use hex_adapters::control::Endpoint;
use hex_adapters::conversations::{AcceptError, SqliteConversationStore};
use hex_adapters::diagnose;
use hex_adapters::http::Tls;
use hex_adapters::imap::{ImapMailbox, Stop};
use hex_adapters::intake::SqliteIntakeStore;
use hex_adapters::secret::Secret;
use hex_adapters::signal::ShutdownSignal;
use hex_adapters::slack::{ADAPTER, SlackSettings, SlackWeb, SocketMode};
use hex_application::{
    AcceptMail, AnswerChat, ChatEvent, ChatRuntime, ClaimedMessage, Clock, DispatchAborted,
    DispatchPending, Dispatched, FailedPage, LedgerError, OperationLedger, Perform, PerformFailed,
    RecoverRuns, Recovery, RegisterOperation, ReportStatus, Retry, RunView, StartFailed,
    StartOperation, Started, Tool, Unrecorded, tool_descriptions,
};
use hex_domain::{ConversationId, OperationId, OperationName, RunId};

/// Environment variables holding the assistant's credentials.
const SLACK_APP_TOKEN: &str = "HEX_SLACK_APP_TOKEN";
const SLACK_BOT_TOKEN: &str = "HEX_SLACK_BOT_TOKEN";
const ANTHROPIC_API_KEY: &str = "HEX_ANTHROPIC_API_KEY";
const ANSWER_WORKERS: usize = 4;
const CLAIM_RETRY: Duration = Duration::from_secs(30);

/// Durable operations: started, inspected and retried over the control socket and dispatched
/// on a worker thread, first every run left pending by an earlier process. `Sync` because the
/// control connections and the worker share them.
pub struct Operations<'a> {
    pub ledger: &'a (dyn OperationLedger + Sync),
    pub perform: &'a (dyn Perform + Sync),
    pub clock: &'a (dyn Clock + Sync),
}

/// Runs the service with the settings at `config_path` until SIGINT or SIGTERM.
pub fn run(
    config_path: &Path,
    operations: Option<Operations<'_>>,
    tools: &[&(dyn Tool + Sync)],
) -> ExitCode {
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
    let assistant = match &settings.assistant {
        None => None,
        Some(assistant) => match Assistant::compose(
            assistant,
            settings
                .state
                .as_deref()
                .expect("settings require state with Slack"),
            tools,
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
        assistant.as_ref(),
        operations,
        tools,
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
    claims: ChatClaims,
}

impl<'a> Assistant<'a> {
    fn compose(
        settings: &'a AssistantSettings,
        state: &Path,
        tools: &[&(dyn Tool + Sync)],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        tool_descriptions(tools)?;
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
            claims: ChatClaims::default(),
            slack_settings: &settings.slack,
            app,
            tls,
        })
    }

    fn receive(&self, shutdown: &ShutdownSignal) {
        let socket_mode = SocketMode {
            settings: self.slack_settings,
            app: &self.app,
            tls: self.tls.as_ref(),
            shutdown,
            channel: &self.slack,
        };
        diagnose!("hex-server: slack: connecting over Socket Mode");
        socket_mode.run(&|request| {
            let result = self.store.accept(request);
            self.claims.accepted(&result);
            if matches!(result, Ok(false)) {
                diagnose!("hex-server: assistant: duplicate message ignored");
            }
            result.map(drop)
        });
    }

    fn answer(&self, shutdown: &ShutdownSignal, tools: &[&(dyn Tool + Sync)]) {
        let tools: Vec<&dyn Tool> = tools.iter().map(|&tool| tool as &dyn Tool).collect();
        let runtime = LiveChat(shutdown);
        let answer = AnswerChat::new(&self.store, &self.model, &self.slack, &tools, &runtime)
            .expect("assistant composition checked these tool registrations");
        let settings = self.slack_settings;
        while let Some((key, message)) = self.claims.next(shutdown, CLAIM_RETRY, |busy| {
            self.store
                .claim(ADAPTER, &settings.team, &settings.main_channel, busy)
        }) {
            if !run_chat(|| answer.run(&message)) {
                diagnose!("hex-server: assistant: step panicked");
                shutdown.wait(CLAIM_RETRY);
            }
            self.claims.release(key);
        }
    }
}

thread_local! {
    static RUNNING_CHAT: Cell<bool> = const { Cell::new(false) };
}

fn run_chat(run: impl FnOnce()) -> bool {
    static INSTALL_HOOK: Once = Once::new();
    INSTALL_HOOK.call_once(|| {
        let default = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            // The default hook prints the payload before catch_unwind can discard it.
            if !RUNNING_CHAT.get() {
                default(info);
            }
        }));
    });
    RUNNING_CHAT.set(true);
    let result = panic::catch_unwind(AssertUnwindSafe(run));
    RUNNING_CHAT.set(false);
    result.is_ok()
}

#[derive(Default)]
struct ChatClaims {
    active: Mutex<ActiveChats>,
    changed: Condvar,
}

#[derive(Default)]
struct ActiveChats {
    stopped: bool,
    busy: Vec<ConversationId>,
}

impl ChatClaims {
    fn lock(&self) -> std::sync::MutexGuard<'_, ActiveChats> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn next(
        &self,
        shutdown: &ShutdownSignal,
        retry: Duration,
        mut find: impl FnMut(&[ConversationId]) -> Result<Option<ClaimedMessage>, LedgerError>,
    ) -> Option<(ConversationId, ClaimedMessage)> {
        let mut active = self.lock();
        while !active.stopped && !shutdown.wait(Duration::ZERO) {
            match find(&active.busy) {
                Ok(Some(message)) => {
                    let key = ConversationId::derive(&message.conversation);
                    active.busy.push(key);
                    return Some((key, message));
                }
                Ok(None) => {
                    active = self
                        .changed
                        .wait(active)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                Err(e) => {
                    drop(active);
                    diagnose!("hex-server: assistant: cannot list pending messages: {e}");
                    if shutdown.wait(retry) {
                        return None;
                    }
                    active = self.lock();
                }
            }
        }
        None
    }

    fn needs_wake(result: &Result<bool, AcceptError>) -> bool {
        // Errors can leave acceptance uncertain; only a definite duplicate needs no wake.
        !matches!(result, Ok(false))
    }

    fn accepted(&self, result: &Result<bool, AcceptError>) {
        if !Self::needs_wake(result) {
            return;
        }
        // Serialize the notification with idle workers checking the store and going to sleep.
        let _active = self.lock();
        self.changed.notify_all();
    }

    fn release(&self, key: ConversationId) {
        let mut active = self.lock();
        let position = active
            .busy
            .iter()
            .position(|busy| *busy == key)
            .expect("live claim");
        active.busy.swap_remove(position);
        self.changed.notify_all();
    }

    fn stop(&self) {
        self.lock().stopped = true;
        self.changed.notify_all();
    }
}

struct LiveChat<'a>(&'a ShutdownSignal);

impl ChatRuntime for LiveChat<'_> {
    fn stopped(&self, wait: Duration) -> bool {
        self.0.wait(wait)
    }

    fn report(&self, event: ChatEvent) {
        match event {
            ChatEvent::Retrying(failure) => diagnose!("hex-server: assistant: retrying: {failure}"),
            ChatEvent::Terminal(failure) => diagnose!("hex-server: assistant: terminal: {failure}"),
            ChatEvent::TypingFailed(e) => {
                diagnose!("hex-server: assistant: typing indication failed: {e}")
            }
            ChatEvent::ReplyPosted => diagnose!("hex-server: assistant: reply posted"),
        }
    }
}

fn serve(
    settings: &Settings,
    stop: &Stop,
    mailbox: Option<(&MailboxSettings, ImapMailbox<'_>)>,
    assistant: Option<&Assistant<'_>>,
    operations: Option<Operations<'_>>,
    tools: &[&(dyn Tool + Sync)],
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
            Some((store, imap, mailbox, state))
        }
        None => None,
    };
    let endpoint = Endpoint::bind(&settings.socket)
        .map_err(|e| diagnose!("hex-server: control socket {socket}: {e}"))?;
    let status = ReportStatus::start();
    diagnose!("hex-server: serving status on {socket}");
    let served = with_workers(
        stop,
        &shutdown,
        assistant.map(|a| &a.claims),
        |scope, wake_extraction| {
            if let Some(assistant) = assistant {
                let shutdown = &shutdown;
                for _ in 0..ANSWER_WORKERS {
                    start_worker(scope, "Slack answerer", move || {
                        assistant.answer(shutdown, tools)
                    })?;
                }
                start_worker(scope, "Slack receiver", move || assistant.receive(shutdown))?;
            }
            if let Some((store, imap, mailbox, state)) = &mail {
                let (wake, woken) = mpsc::sync_channel(1);
                start_worker(scope, "Document extraction", move || {
                    extraction::run(
                        state,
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
        },
    );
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
    claims: Option<&ChatClaims>,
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
        if let Some(claims) = claims {
            claims.stop();
        }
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
    use std::time::Instant;

    use hex_adapters::clock::SystemClock;
    use hex_adapters::ledger::SqliteLedger;
    use hex_application::PendingRun;

    use super::*;

    fn message(ts: &str) -> ClaimedMessage {
        use hex_domain::{ChatAdapter, ChatId, Conversation, MessageId, MessageTs};

        let conversation = Conversation {
            adapter: ChatAdapter::new("slack"),
            workspace: ChatId::parse("T1").unwrap(),
            channel: ChatId::parse("D1").unwrap(),
            root: MessageTs::parse(ts).unwrap(),
        };
        ClaimedMessage {
            id: MessageId::derive(&conversation, &conversation.root),
            conversation,
        }
    }

    #[test]
    fn only_chat_panic_payloads_are_suppressed() {
        const CHILD: &str = "HEX_TEST_CHAT_PANIC_HOOK";
        if std::env::var_os(CHILD).is_some() {
            assert!(!run_chat(|| panic!("private chat panic payload")));
            assert!(panic::catch_unwind(|| panic!("same-thread ordinary panic")).is_err());
            assert!(
                std::thread::spawn(|| panic!("ordinary panic payload"))
                    .join()
                    .is_err()
            );
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::only_chat_panic_payloads_are_suppressed",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        assert!(!stderr.contains("private chat panic payload"));
        assert!(stderr.contains("same-thread ordinary panic"), "{stderr}");
        assert!(stderr.contains("ordinary panic payload"), "{stderr}");
    }

    #[test]
    fn one_worker_retries_a_failed_listing_without_notification() {
        let retry = Duration::from_millis(50);
        let claims = ChatClaims::default();
        let shutdown = ShutdownSignal::unregistered().unwrap();
        let (send, received) = mpsc::channel();
        let message = message("1.1");
        let expected = message.id;

        thread::scope(|scope| {
            let claims = &claims;
            let shutdown = &shutdown;
            scope.spawn(move || {
                let mut pending = Some(message);
                let mut failure = None::<Instant>;
                let mut elapsed = None;
                let claimed = claims.next(shutdown, retry, |_| {
                    let Some(failed_at) = failure else {
                        failure = Some(Instant::now());
                        return Err(LedgerError::InUse);
                    };
                    elapsed = Some(failed_at.elapsed());
                    Ok(pending.take())
                });
                send.send((claimed.map(|(_, message)| message.id), elapsed))
                    .unwrap();
            });
            let result = received.recv_timeout(Duration::from_secs(2));
            shutdown.raise();
            claims.stop();
            let (claimed, elapsed) = result.expect("listing must recover within 2 s");
            assert_eq!(claimed, Some(expected));
            assert!(
                elapsed.is_some_and(|elapsed| elapsed >= retry),
                "listing retried before {retry:?}: {elapsed:?}"
            );
        });
    }

    #[test]
    fn shutdown_before_claim_skips_listing() {
        let claims = ChatClaims::default();
        let shutdown = ShutdownSignal::unregistered().unwrap();
        shutdown.raise();

        let mut listings = 0;
        let result = claims.next(&shutdown, CLAIM_RETRY, |_| {
            listings += 1;
            Err(LedgerError::InUse)
        });
        assert!(result.is_none(), "shutdown must return no claim");
        assert_eq!(listings, 0, "shutdown must skip listing");
    }

    #[test]
    fn shutdown_interrupts_a_failed_listing_retry() {
        let retry = Duration::from_secs(4);
        let bound = Duration::from_secs(2);
        let claims = ChatClaims::default();
        let shutdown = ShutdownSignal::unregistered().unwrap();
        let (listed, listing) = mpsc::channel();
        let (send, received) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| {
                let mut count = 0;
                let mut first = None;
                let result = claims.next(&shutdown, retry, |_| {
                    count += 1;
                    if count == 1 {
                        first = Some(Instant::now());
                        let _ = listed.send(());
                    }
                    Err(LedgerError::InUse)
                });
                let _ = send.send((result.is_none(), count, first.map(|at| at.elapsed())));
            });

            let initial = listing.recv_timeout(bound);
            // Entering the wait after this pause weakens the test. Descheduling the worker
            // for about 2 s after its first listing can fail it even if shutdown is correct.
            thread::sleep(Duration::from_millis(100));
            shutdown.raise();
            let result = received.recv_timeout(retry + bound);
            claims.stop();

            initial.expect("first listing must run");
            let (stopped, count, elapsed) = result.expect("shutdown must end the retry wait");
            assert!(stopped, "shutdown must return no claim");
            assert_eq!(count, 1, "shutdown must not relist");
            assert!(
                elapsed.is_some_and(|elapsed| elapsed < bound),
                "listing backoff ignored shutdown: {elapsed:?}"
            );
        });
    }

    #[test]
    fn only_a_definite_duplicate_needs_no_wake() {
        assert!(!ChatClaims::needs_wake(&Ok(false)));
        assert!(ChatClaims::needs_wake(&Ok(true)));
        assert!(ChatClaims::needs_wake(&Err(AcceptError::Failed(
            LedgerError::InUse
        ))));
        assert!(ChatClaims::needs_wake(&Err(AcceptError::Undetermined(
            LedgerError::InUse
        ))));
    }

    #[test]
    fn uncertain_errors_and_new_acceptances_wake_idle_claims() {
        let claims = ChatClaims::default();
        let shutdown = ShutdownSignal::unregistered().unwrap();
        let (listed, listing) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| {
                claims.next(&shutdown, CLAIM_RETRY, |_| {
                    listed.send(()).unwrap();
                    Ok(None)
                });
            });
            let bound = Duration::from_secs(2);
            let initial = listing.recv_timeout(bound);
            claims.accepted(&Err(AcceptError::Failed(LedgerError::Storage {
                during: "commit the question",
                cause: hex_application::StorageCause::Io,
            })));
            let uncertain = listing.recv_timeout(bound);
            claims.accepted(&Ok(true));
            let accepted = listing.recv_timeout(bound);
            claims.stop();

            assert_eq!(initial, Ok(()), "initial listing");
            assert_eq!(uncertain, Ok(()), "uncertain acceptance wake");
            assert_eq!(accepted, Ok(()), "new acceptance wake");
        });
    }

    #[test]
    fn one_failed_listing_does_not_strand_an_unrelated_conversation() {
        // Each peer has at most 2 s to claim its message before the failing worker can retry.
        let retry = Duration::from_secs(4);
        let claims = ChatClaims::default();
        let shutdown = ShutdownSignal::unregistered().unwrap();
        let (ready, idle) = mpsc::channel();
        let (error, failed) = mpsc::channel();
        let (send, received) = mpsc::channel();
        let (relist, relisted) = mpsc::channel();
        let pending = Mutex::new((Vec::<ClaimedMessage>::new(), false, None));

        thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    if let Some((_, message)) = claims.next(&shutdown, retry, |_| {
                        let (queue, fail_once, failure) = &mut *pending.lock().unwrap();
                        let worker = thread::current().id();
                        if std::mem::take(fail_once) {
                            error.send(()).unwrap();
                            *failure = Some((worker, Instant::now()));
                            return Err(LedgerError::InUse);
                        }
                        if let Some((failed_worker, failed_at)) = *failure
                            && worker == failed_worker
                        {
                            relist.send((failed_at.elapsed(), queue.len())).unwrap();
                        }
                        if queue.is_empty() {
                            ready.send(()).unwrap();
                            return Ok(None);
                        }
                        Ok(Some(queue.remove(0)))
                    }) {
                        // Leave this Conversation claimed until both claims have been observed.
                        send.send(message).unwrap();
                    }
                });
            }
            let wait = Duration::from_secs(2);
            let result = (|| {
                for _ in 0..3 {
                    idle.recv_timeout(wait)?;
                }
                *pending.lock().unwrap() = (vec![message("1.1"), message("2.1")], true, None);
                claims.accepted(&Ok(true));
                failed.recv_timeout(wait)?;
                Ok::<_, mpsc::RecvTimeoutError>([
                    received.recv_timeout(wait)?.conversation.root,
                    received.recv_timeout(wait)?.conversation.root,
                ])
            })();
            let relist = relisted.recv_timeout(retry + wait);
            shutdown.raise();
            claims.stop();
            let roots = result.expect("both messages must be claimed before listing retries");
            let mut roots = roots.each_ref().map(hex_domain::MessageTs::as_str);
            roots.sort();
            assert_eq!(roots, ["1.1", "2.1"]);
            let (elapsed, remaining) = relist.expect("failed worker must list again");
            assert!(
                elapsed >= retry,
                "failed worker listed again before {retry:?}: {elapsed:?}"
            );
            assert_eq!(
                remaining, 0,
                "other workers must claim both messages before the failed worker lists again"
            );
        });
    }

    #[test]
    fn failed_worker_start_signals_shutdown_before_joining() {
        let (done, result) = mpsc::channel();
        thread::spawn(move || {
            let shutdown = ShutdownSignal::unregistered().unwrap();
            let stop = Stop::new();
            let claims = ChatClaims::default();
            let (listed, listing) = mpsc::channel();
            let started = with_workers(&stop, &shutdown, Some(&claims), |scope, _| {
                scope.spawn(|| assert!(shutdown.wait(Duration::from_secs(60))));
                let (claims, shutdown) = (&claims, &shutdown);
                scope.spawn(move || {
                    assert!(
                        claims
                            .next(shutdown, CLAIM_RETRY, |_| {
                                listed.send(()).unwrap();
                                Ok(None)
                            })
                            .is_none()
                    );
                });
                listing.recv_timeout(Duration::from_secs(1)).unwrap();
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
