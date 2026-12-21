//! hex service: the composition root. Selects the concrete services, then serves the local
//! control socket, and the Slack assistant when configured, until SIGINT or SIGTERM.

use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

use hex_adapters::anthropic::Anthropic;
use hex_adapters::config::{self, AssistantSettings, Settings};
use hex_adapters::control::Endpoint;
use hex_adapters::diagnose;
use hex_adapters::http::Tls;
use hex_adapters::secret::Secret;
use hex_adapters::signal::ShutdownSignal;
use hex_adapters::slack::{SlackSettings, SlackWeb, SocketMode};
use hex_application::{
    AnswerChat, Answered, ChatRequest, Clock, DispatchAborted, DispatchPending, Dispatched,
    OperationLedger, Perform, RegisterOperation, ReportStatus, StartFailed, StartOperation,
    Started, Unrecorded,
};
use hex_domain::OperationName;

/// Environment variables holding the assistant's credentials.
const SLACK_APP_TOKEN: &str = "HEX_SLACK_APP_TOKEN";
const SLACK_BOT_TOKEN: &str = "HEX_SLACK_BOT_TOKEN";
const ANTHROPIC_API_KEY: &str = "HEX_ANTHROPIC_API_KEY";
/// Admitted requests waiting for an answer; further ones are dropped until one is answered.
const QUEUE: usize = 16;

/// Durable operations: started over the control socket and dispatched on a worker thread,
/// first every run left pending by an earlier process. `Sync` because the control
/// connections and the worker share them.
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
    let assistant = match &settings.assistant {
        None => None,
        Some(assistant) => match Assistant::compose(assistant) {
            Ok(assistant) => Some(assistant),
            Err(e) => {
                diagnose!("hex-server: assistant: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    match serve(&settings, assistant.as_ref(), operations) {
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
}

impl<'a> Assistant<'a> {
    fn compose(settings: &'a AssistantSettings) -> Result<Self, Box<dyn std::error::Error>> {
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
        let answer = AnswerChat::new(&self.model, &self.slack);
        while let Ok(request) = requests.recv() {
            if shutdown.wait(Duration::ZERO) {
                break;
            }
            report_answer(answer.answer(&request));
        }
    }
}

/// Logs what answering a request did, without its content.
fn report_answer(answered: Answered) {
    if let Err(e) = answered.typing {
        diagnose!("hex-server: assistant: typing indication failed: {e}");
    }
    if let Err(e) = answered.answer {
        diagnose!("hex-server: assistant: no answer, explained in the conversation: {e}");
    }
    match answered.reply {
        Ok(()) => diagnose!("hex-server: assistant: reply posted"),
        Err(e) => diagnose!("hex-server: assistant: reply not posted: {e}"),
    }
}

fn serve(
    settings: &Settings,
    assistant: Option<&Assistant<'_>>,
    operations: Option<Operations<'_>>,
) -> Result<(), ()> {
    let socket = settings.socket.as_path().display();
    // Before binding, so a signal as soon as the socket exists still shuts down cleanly.
    let shutdown = ShutdownSignal::install()
        .map_err(|e| diagnose!("hex-server: cannot install signal handlers: {e}"))?;
    let endpoint = Endpoint::bind(&settings.socket)
        .map_err(|e| diagnose!("hex-server: control socket {socket}: {e}"))?;
    let status = ReportStatus::start();
    diagnose!("hex-server: serving status on {socket}");
    let served = thread::scope(|scope| {
        if let Some(assistant) = assistant {
            let (queue, requests) = mpsc::sync_channel(QUEUE);
            let shutdown = &shutdown;
            scope.spawn(move || assistant.receive(queue, shutdown));
            scope.spawn(move || assistant.answer(requests, shutdown));
        }
        let served = serve_control(&endpoint, &status, operations, &shutdown);
        // Also when the control socket failed: the assistant's threads stop on this signal.
        shutdown.raise();
        served
    });
    drop(endpoint);
    served.map_err(|e| diagnose!("hex-server: control socket {socket} failed: {e}"))
}

/// Serves the control socket until shutdown, with the operations worker when composed.
fn serve_control(
    endpoint: &Endpoint,
    status: &ReportStatus,
    operations: Option<Operations<'_>>,
    shutdown: &ShutdownSignal,
) -> std::io::Result<()> {
    match operations {
        None => endpoint.serve(status, None, shutdown),
        Some(operations) => thread::scope(|scope| {
            // One pending wake-up suffices: each pass reads every pending run.
            let (wake, woken) = mpsc::sync_channel(1);
            scope.spawn(move || {
                let dispatch =
                    DispatchPending::new(operations.ledger, operations.perform, operations.clock);
                // Recovery is the first pass; it ends once the last wake handle is gone.
                loop {
                    report(dispatch.dispatch());
                    if woken.recv().is_err() {
                        break;
                    }
                }
            });
            let starts = WakingStart {
                operations: &operations,
                wake,
            };
            endpoint.serve(status, Some(&starts), shutdown)
        }),
    }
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
        diagnose!("hex-server: {run} failed, pending under a new run: {e}");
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

/// Registers an operation, then wakes the worker to dispatch it.
struct WakingStart<'a> {
    operations: &'a Operations<'a>,
    wake: SyncSender<()>,
}

impl StartOperation for WakingStart<'_> {
    fn start(&self, name: &OperationName) -> Result<Started, StartFailed> {
        let started =
            RegisterOperation::new(self.operations.ledger, self.operations.clock).start(name)?;
        match self.wake.try_send(()) {
            // Full means a wake-up is already pending.
            Ok(()) | Err(TrySendError::Full(())) => Ok(started),
            // The worker is gone (it panicked): the start stays accepted, for a restart.
            Err(TrySendError::Disconnected(())) => Err(StartFailed::NotDispatching {
                operation: started.operation,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use hex_adapters::clock::SystemClock;
    use hex_adapters::ledger::SqliteLedger;
    use hex_application::{PendingRun, PerformFailed};
    use hex_domain::OperationId;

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
        let starts = WakingStart {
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
}
