//! Spike #81 Durare adapter: embedded Durare 0.5 over SQLite, one process per role.
//!
//! - `worker`: runs the Intake and consumer workflows and recovers unfinished ones on start.
//! - `accept`: the Application `IntakeWorkflow` port, enqueueing one Intake durably.
//! - `progress`: the Application `FanOutProgress` port, printed as JSON.
//! - `verify`: Durare's pre-deploy check, replaying one Intake's history against this code.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use application::{
    AcceptError, Acceptance, DocumentReceived, FanOutProgress, Intake, IntakeWorkflow, Progress,
    RunState,
};
use durare::{
    DurableContext, DurableEngine, Error, ListFilter, SqliteProvider, StateProvider, StepOptions,
    WorkflowOptions, WorkflowQueue, WorkflowStatus,
};
use peer::contract::{Args, Deps, Variant, announce};

const INTAKE_WORKFLOW: &str = "intake";
const CONSUMER_WORKFLOW: &str = "document_received";
const INTAKE_QUEUE: &str = "intake";
const HANDOFF_QUEUE: &str = "handoffs";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("intake-durare: {e}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let args = Args::from_env()?;
    let db = args.get("db")?;
    // The engine stamps runs with this version and recovers only runs carrying it.
    let app_version = args.get("app-version")?;
    match args.command.as_str() {
        "worker" => {
            let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
            runtime.block_on(worker(&args, db, app_version))
        }
        "accept" => {
            let port = DurareIntakes::connect(db, app_version)?;
            let acceptance = port.accept(&args.intake()?).map_err(|e| e.to_string())?;
            announce(serde_json::to_string(&acceptance).unwrap());
            Ok(())
        }
        "progress" => {
            let port = DurareIntakes::connect(db, app_version)?;
            let progress = port.progress(&args.intake()?).map_err(|e| e.to_string())?;
            announce(serde_json::to_string(&progress).unwrap());
            Ok(())
        }
        "verify" => {
            let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
            runtime.block_on(async {
                let engine = engine(&args, db, app_version).await?;
                let id = args.intake()?.id().uuid().to_string();
                let report = engine.verify_replay(&id).await.map_err(|e| e.to_string())?;
                announce(format_args!(
                    "divergence={:?} matched={} recorded={}",
                    report.divergence, report.matched, report.recorded
                ));
                Ok(())
            })
        }
        other => Err(format!("unknown command {other}")),
    }
}

async fn worker(args: &Args, db: &str, app_version: &str) -> Result<(), String> {
    let engine = engine(args, db, app_version).await?;
    // Recover before `launch`: `launch` starts the queue dispatchers, and a later `recover`
    // would requeue a run a dispatcher had just claimed (live, not stopped) and run it twice.
    // `recover` requires every selected run's previous execution to have stopped; the harness
    // runs one worker per database and SIGKILLs it before starting the next.
    let recovered = engine.recover().await.map_err(|e| e.to_string())?;
    engine.launch().await.map_err(|e| e.to_string())?;
    announce(format_args!("READY recovered={recovered}"));
    std::future::pending::<()>().await;
    Ok(())
}

async fn engine(args: &Args, db: &str, app_version: &str) -> Result<DurableEngine, String> {
    let deps = Arc::new(args.deps()?);
    let mut builder = DurableEngine::connect(db)
        .await
        .map_err(|e| e.to_string())?;
    let poll = Duration::from_millis(50);
    let intake_deps = deps.clone();
    builder
        .app_version(app_version)
        .executor_id("spike-81-worker")
        .register_queue(WorkflowQueue::new(INTAKE_QUEUE).base_polling_interval(poll))
        .register_queue(
            WorkflowQueue::new(HANDOFF_QUEUE)
                .worker_concurrency(16)
                .base_polling_interval(poll),
        )
        .register(INTAKE_WORKFLOW, move |ctx, intake| {
            intake_workflow(ctx, intake, intake_deps.clone())
        })
        .register(CONSUMER_WORKFLOW, move |ctx, event| {
            consumer_workflow(ctx, event, deps.clone())
        });
    builder.build().await.map_err(|e| e.to_string())
}

async fn intake_workflow(
    ctx: DurableContext,
    intake: Intake,
    deps: Arc<Deps>,
) -> durare::Result<()> {
    let mut events: Vec<DocumentReceived> = intake.document_received().collect();
    let reverse = match deps.variant {
        Variant::V1 => false,
        Variant::V2 => true,
        Variant::V2Versioned => ctx.patch("reverse-handoff-order").await?,
    };
    if reverse {
        events.reverse();
    }
    for (accepted, event) in (1..).zip(events) {
        // Durable acceptance: the child row is ENQUEUED and the parent's link checkpointed.
        let options = WorkflowOptions::with_id(event.id.uuid().to_string()).queue(HANDOFF_QUEUE);
        ctx.start_workflow::<_, ()>(CONSUMER_WORKFLOW, event, options)
            .await?;
        deps.handed_off(accepted, &event).await;
    }
    // The parent never awaits its consumers.
    Ok(())
}

async fn consumer_workflow(
    ctx: DurableContext,
    event: DocumentReceived,
    deps: Arc<Deps>,
) -> durare::Result<()> {
    let options = StepOptions::new("consume")
        .max_retries(deps.attempts.saturating_sub(1))
        .base_interval(Duration::from_millis(100))
        .max_interval(Duration::from_secs(1));
    let refused = ctx
        .step_with(options, move || {
            let consumer = deps.consumer.clone();
            let deps = deps.clone();
            async move {
                let outcome = tokio::task::spawn_blocking(move || consumer.consume(&event))
                    .await
                    .map_err(|_| Error::app("consumer panicked"))?;
                match outcome {
                    Ok(()) => {
                        deps.effect_done(&event).await;
                        Ok(false)
                    }
                    Err(e) if e.is_retried() => Err(Error::app(e.to_string())),
                    // Recorded as the step's result, so replay never asks the peer again.
                    Err(_) => Ok(true),
                }
            }
        })
        .await?;
    if refused {
        Err(Error::app("consumer refused the handoff"))
    } else {
        Ok(())
    }
}

/// The Application ports over the same SQLite state, without running any workflow.
struct DurareIntakes {
    provider: Arc<SqliteProvider>,
    app_version: String,
    runtime: tokio::runtime::Runtime,
}

impl DurareIntakes {
    fn connect(db: &str, app_version: &str) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let provider = runtime.block_on(async {
            let provider = SqliteProvider::connect(db).await?;
            provider.init().await?;
            durare::Result::Ok(provider)
        });
        Ok(Self {
            provider: Arc::new(provider.map_err(|e| e.to_string())?),
            app_version: app_version.to_owned(),
            runtime,
        })
    }
}

impl IntakeWorkflow for DurareIntakes {
    fn accept(&self, intake: &Intake) -> Result<Acceptance, AcceptError> {
        let input = serde_json::to_value(intake).map_err(|_| AcceptError::Unavailable)?;
        let mut row = WorkflowStatus::new(
            intake.id().uuid().to_string(),
            INTAKE_WORKFLOW,
            input,
            durare::STATUS_ENQUEUED,
            "",
            &self.app_version,
        );
        row.queue_name = Some(INTAKE_QUEUE.to_owned());
        // Through the `StateProvider` SPI, not `Client::enqueue`: only the SPI reports whether
        // the row was inserted (DO NOTHING on conflict), which separates `Accepted` from
        // `AlreadyAccepted`. Ties this adapter to Durare's `workflow_status` row schema.
        match self
            .runtime
            .block_on(self.provider.insert_workflow_status(row))
        {
            Ok((_, true)) => Ok(Acceptance::Accepted),
            Ok((_, false)) => Ok(Acceptance::AlreadyAccepted),
            Err(_) => Err(AcceptError::Uncertain),
        }
    }
}

impl FanOutProgress for DurareIntakes {
    fn progress(&self, intake: &Intake) -> Result<Progress, AcceptError> {
        let ids = std::iter::once(intake.id().uuid())
            .chain(intake.document_received().map(|e| e.id.uuid()))
            .map(|uuid| uuid.to_string())
            .collect();
        let filter = ListFilter {
            workflow_ids: ids,
            ..ListFilter::default()
        };
        let rows = self
            .runtime
            .block_on(self.provider.list_workflows(&filter))
            .map_err(|_| AcceptError::Unavailable)?;
        Ok(Progress::new(intake, |uuid| {
            let key = uuid.to_string();
            rows.iter()
                .find(|r| r.id == key)
                .map_or(RunState::Absent, |r| match r.status.as_str() {
                    durare::STATUS_SUCCESS => RunState::Succeeded,
                    durare::STATUS_ERROR
                    | durare::STATUS_CANCELLED
                    | durare::STATUS_MAX_RECOVERY_ATTEMPTS_EXCEEDED => RunState::Failed,
                    _ => RunState::Unfinished,
                })
        }))
    }
}
