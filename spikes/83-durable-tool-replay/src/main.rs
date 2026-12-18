//! `conversation-restate`: one assistant Conversation as a Restate workflow.
//!
//! - `worker --listen IP:PORT --db FILE --model-url http://IP:PORT [--halt CUT]`: serves the
//!   workflow on a loopback HTTP/2 endpoint for a self-hosted restate-server. Both addresses
//!   must be loopback IP literals; only `seed` creates the store.
//! - `seed --db FILE --run RUN_ID --work TEXT`: creates the control store with one failed Run.
//!
//! The Restate adapter. The agent loop is #82's synchronous `rig_loop::agent::run`, on its own
//! thread; its model and tool ports send each step to the handler, which runs it in `ctx.run`
//! and hands the journaled result back. Replay after a restart re-runs the loop from the
//! prompt and answers every recorded step from the journal.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use durable_tool_replay::application::{
    Conversation, ConversationId, RetryWorkflowTool, RunId, TOOL_SPECS,
};
use durable_tool_replay::halt::Halt;
use durable_tool_replay::run_store::SqliteRuns;
use restate_sdk::prelude::*;
use rig_core::providers::anthropic::AnthropicConfig;
use rig_loop::agent::{self, LanguageModel, Limits, ToolInfraError, ToolRunner, ToolSpec};
use rig_loop::model::{Cause, ModelError};
use rig_loop::rig_anthropic::RigAnthropic;
use rig_loop::transcript::{AssistantTurn, Entry, ToolCall, ToolOutcome, TranscriptStore};
use tokio::sync::{mpsc, oneshot};

/// A proxy address nothing can listen on: connections to port 0 fail.
const DEAD_PROXY: &str = "http://127.0.0.1:0";

const LIMITS: Limits = Limits {
    max_model_calls: 4,
    max_tool_calls: 4,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("conversation-restate: {e}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let command = args.next().ok_or("missing command")?;
    let mut flags = HashMap::new();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        if flags.insert(flag.clone(), value).is_some() {
            return Err(format!("repeated flag {flag}"));
        }
    }
    // Checked before any side effect: a mistyped flag (`--hlat`) must not run without it.
    let known: &[&str] = match command.as_str() {
        "seed" => &["--db", "--run", "--work"],
        "worker" => &["--listen", "--db", "--model-url", "--halt"],
        other => return Err(format!("unknown command {other}")),
    };
    if let Some(unknown) = flags.keys().find(|f| !known.contains(&f.as_str())) {
        return Err(format!("unknown flag {unknown} for {command}"));
    }
    let flag = |name: &str| {
        flags
            .get(name)
            .map(String::as_str)
            .ok_or(format!("missing {name}"))
    };
    let db = PathBuf::from(flag("--db")?);
    match command.as_str() {
        "seed" => {
            let run: RunId = flag("--run")?.parse().map_err(|_| "invalid --run")?;
            SqliteRuns::new(db, None)
                .seed_failed(run, flag("--work")?)
                .map_err(|e| e.to_string())
        }
        "worker" => {
            let halt = match flags.get("--halt") {
                Some(name) => Some(Halt::parse(name).ok_or("invalid --halt")?),
                None => None,
            };
            let listen =
                loopback(flag("--listen")?).ok_or("--listen must be a loopback IP:PORT")?;
            let url = flag("--model-url")?;
            let peer = url
                .strip_prefix("http://")
                .and_then(loopback)
                .filter(|peer| format!("http://{peer}") == url)
                .ok_or("--model-url must be http://IP:PORT with a loopback IP")?;
            // Rig's shared reqwest client reads proxies from the environment on first use and
            // follows cross-origin redirects. Every host but a loopback IP goes to a dead proxy,
            // so neither a configured proxy nor a redirect takes model traffic off loopback.
            // SAFETY: still single-threaded; no runtime or thread exists yet.
            unsafe {
                // CGI mode would turn every proxy rule off.
                std::env::remove_var("REQUEST_METHOD");
                std::env::set_var("NO_PROXY", "127.0.0.0/8,::1");
                std::env::set_var("HTTP_PROXY", DEAD_PROXY);
                std::env::set_var("HTTPS_PROXY", DEAD_PROXY);
            }
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let listener = runtime
                .block_on(tokio::net::TcpListener::bind(listen))
                .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
            // Synthetic credential: the spike only talks to a loopback peer.
            let config =
                AnthropicConfig::new("synthetic-not-a-key").with_base_url(format!("http://{peer}"));
            let model = RigAnthropic::new(config, "spike-model", Duration::from_secs(5))
                .map_err(|e| e.to_string())?;
            let deps = Arc::new(Deps {
                model: Arc::new(model),
                db,
                halt,
            });
            // The last `deps` drops here, outside the runtime: Rig's own runtime inside it
            // must not be dropped in an async context.
            runtime.block_on(serve(listener, deps.clone()))
        }
        _ => unreachable!("command checked above"),
    }
}

/// A literal socket address on a loopback IP; no host names, no wildcard.
fn loopback(addr: &str) -> Option<SocketAddr> {
    addr.parse::<SocketAddr>()
        .ok()
        .filter(|addr| addr.ip().is_loopback())
}

async fn serve(listener: tokio::net::TcpListener, deps: Arc<Deps>) -> Result<(), String> {
    let endpoint = Endpoint::builder().bind(ConversationFlow(deps)).build();
    println!(
        "READY {}",
        listener.local_addr().map_err(|e| e.to_string())?
    );
    HttpServer::new(endpoint).serve(listener).await;
    Ok(())
}

/// Explicitly constructed in `run`; no container (ADR 0010).
struct Deps {
    model: Arc<RigAnthropic>,
    db: PathBuf,
    halt: Option<Halt>,
}

/// One step the loop asks the handler to run durably, with where to send its result.
enum Step {
    Model {
        entries: Vec<Entry>,
        reply: std_mpsc::Sender<AssistantTurn>,
    },
    Tool {
        call: ToolCall,
        reply: std_mpsc::Sender<ToolOutcome>,
    },
    Finished(Result<String, String>),
}

/// The Conversation lives in the journal: the loop's store only holds this replay's entries.
struct ReplayStore(Vec<Entry>);

impl TranscriptStore for ReplayStore {
    fn load(&self) -> std::io::Result<Vec<Entry>> {
        Ok(self.0.clone())
    }

    fn append(&mut self, entry: Entry) -> std::io::Result<()> {
        self.0.push(entry);
        Ok(())
    }
}

struct JournaledModel {
    model: Arc<RigAnthropic>,
    steps: mpsc::Sender<Step>,
}

impl LanguageModel for JournaledModel {
    fn validate(&self, turn: &AssistantTurn) -> Result<(), ModelError> {
        self.model.validate(turn)
    }

    /// `tools` are always `TOOL_SPECS`; the handler passes them itself.
    fn complete(
        &self,
        entries: &[Entry],
        _tools: &[ToolSpec],
    ) -> Result<AssistantTurn, ModelError> {
        let (reply, result) = std_mpsc::channel();
        // Fails only once the handler is gone; nothing reads the error then.
        let gone = ModelError::Retryable(Cause::Transport);
        self.steps
            .blocking_send(Step::Model {
                entries: entries.to_vec(),
                reply,
            })
            .map_err(|_| gone)?;
        result.recv().map_err(|_| gone)
    }
}

struct JournaledTools {
    steps: mpsc::Sender<Step>,
}

impl ToolRunner for JournaledTools {
    fn specs(&self) -> &[ToolSpec] {
        &TOOL_SPECS
    }

    fn run(&mut self, call: &ToolCall) -> Result<ToolOutcome, ToolInfraError> {
        let (reply, result) = std_mpsc::channel();
        let gone = || ToolInfraError {
            tool: call.name.clone(),
        };
        self.steps
            .blocking_send(Step::Tool {
                call: call.clone(),
                reply,
            })
            .map_err(|_| gone())?;
        result.recv().map_err(|_| gone())
    }
}

fn retry_policy() -> RunRetryPolicy {
    RunRetryPolicy::new()
        .max_attempts(5)
        .initial_delay(Duration::from_millis(100))
        .exponentiation_factor(2.0)
        .max_delay(Duration::from_secs(1))
}

pub struct ConversationFlow(Arc<Deps>);

#[restate_sdk::workflow]
impl ConversationFlow {
    #[handler]
    async fn run(
        &self,
        ctx: WorkflowContext<'_>,
        conversation: Json<Conversation>,
    ) -> HandlerResult<String> {
        let Conversation { id, prompt } = conversation.into_inner();
        if ctx.key() != id.to_string() {
            return Err(TerminalError::new("Conversation ID differs from the workflow key").into());
        }
        let deps = &self.0;
        let (steps_tx, mut steps) = mpsc::channel(1);
        let model = JournaledModel {
            model: deps.model.clone(),
            steps: steps_tx.clone(),
        };
        std::thread::spawn(move || {
            let mut store = ReplayStore(vec![Entry::User { text: prompt }]);
            let mut tools = JournaledTools {
                steps: steps_tx.clone(),
            };
            let result =
                agent::run(&mut store, &model, &mut tools, LIMITS).map_err(|e| e.to_string());
            let _ = steps_tx.blocking_send(Step::Finished(result));
        });
        while let Some(step) = steps.recv().await {
            match step {
                Step::Model { entries, reply } => {
                    let turn = ctx
                        .run(|| complete(deps.model.clone(), entries))
                        .name("model")
                        .retry_policy(retry_policy())
                        .await?;
                    let _ = reply.send(turn.into_inner());
                }
                Step::Tool { call, reply } => {
                    let outcome = ctx
                        .run(|| retry_workflow(deps.clone(), id, call))
                        .name("tool")
                        .retry_policy(retry_policy())
                        .await?;
                    // The SDK resolves `ctx.run` only once the server acknowledged the
                    // proposed result (protocol v7 ack, else the stored notification).
                    if Halt::AfterCheckpoint.hit(deps.halt) {
                        std::future::pending::<()>().await;
                    }
                    let _ = reply.send(outcome.into_inner());
                }
                Step::Finished(Ok(answer)) => return Ok(answer),
                Step::Finished(Err(e)) => return Err(TerminalError::new(e).into()),
            }
        }
        Err("agent loop ended without an answer".into())
    }
}

/// Rig blocks on its own current-thread runtime, so it runs on a thread outside Restate's.
async fn complete(
    model: Arc<RigAnthropic>,
    entries: Vec<Entry>,
) -> HandlerResult<Json<AssistantTurn>> {
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(model.complete(&entries, &TOOL_SPECS));
    });
    match rx.await {
        Ok(Ok(turn)) => Ok(Json(turn)),
        Ok(Err(e @ ModelError::Permanent(_))) => Err(TerminalError::new(e.to_string()).into()),
        Ok(Err(e)) => Err(e.to_string().into()),
        Err(_) => Err("model thread died".into()),
    }
}

async fn retry_workflow(
    deps: Arc<Deps>,
    conversation: ConversationId,
    call: ToolCall,
) -> HandlerResult<Json<ToolOutcome>> {
    let outcome = tokio::task::spawn_blocking(move || {
        let control = SqliteRuns::new(&deps.db, deps.halt);
        RetryWorkflowTool {
            conversation,
            control: &control,
        }
        .run(&call)
    })
    .await
    .map_err(|_| "tool thread died")?;
    match outcome {
        Ok(outcome) => Ok(Json(outcome)),
        Err(e) => Err(format!("tool infrastructure failure in {}", e.tool).into()),
    }
}
