//! Spike #81 Restate adapter: a Restate 0.14 SDK service endpoint behind a self-hosted
//! restate-server, one process per role.
//!
//! - `worker`: serves the Intake and consumer workflows on a loopback HTTP/2 endpoint.
//! - `register`: registers an endpoint as a deployment with the server's admin API.
//! - `accept`: the Application `IntakeWorkflow` port, through the server's ingress.
//! - `progress`: the Application `FanOutProgress` port, printed as JSON.
//! - `diagnose`: raw invocation rows for one Intake, for evidence only.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use application::{
    AcceptError, Acceptance, DocumentReceived, FanOutProgress, Intake, IntakeWorkflow, Progress,
    RunState,
};
use peer::contract::{Args, Deps, Variant, announce};
use restate_sdk::ingress::{ReqwestClient, SendStatus};
use restate_sdk::prelude::*;
use serde_json::{Value, json};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("intake-restate: {e}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let args = Args::from_env()?;
    match args.command.as_str() {
        "worker" => runtime(true)?.block_on(worker(&args)),
        "register" => runtime(false)?.block_on(register(args.get("admin")?, args.get("endpoint")?)),
        "accept" => {
            let port = RestateIntakes::connect(&args)?;
            let acceptance = port.accept(&args.intake()?).map_err(|e| e.to_string())?;
            announce(serde_json::to_string(&acceptance).unwrap());
            Ok(())
        }
        "progress" => {
            let port = RestateIntakes::connect(&args)?;
            let progress = port.progress(&args.intake()?).map_err(|e| e.to_string())?;
            announce(serde_json::to_string(&progress).unwrap());
            Ok(())
        }
        "diagnose" => {
            let port = RestateIntakes::connect(&args)?;
            let rows = port
                .runtime
                .block_on(port.invocations(&args.intake()?, DIAGNOSE_COLUMNS))?;
            announce(Value::Array(rows));
            Ok(())
        }
        other => Err(format!("unknown command {other}")),
    }
}

fn runtime(multi_thread: bool) -> Result<tokio::runtime::Runtime, String> {
    let mut builder = if multi_thread {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    builder.enable_all().build().map_err(|e| e.to_string())
}

pub struct IntakeFlow(Arc<Deps>);

pub struct DocumentReceivedFlow(Arc<Deps>);

#[restate_sdk::workflow]
impl IntakeFlow {
    #[handler]
    async fn run(&self, ctx: WorkflowContext<'_>, intake: Json<Intake>) -> HandlerResult<()> {
        let mut events: Vec<DocumentReceived> = intake.into_inner().document_received().collect();
        if self.0.variant == Variant::V2 {
            events.reverse();
        }
        for (accepted, event) in (1..).zip(events) {
            // Durable acceptance: awaiting the send waits for the server to assign the
            // consumer's invocation, keyed by the handoff's stable ID.
            ctx.workflow_client::<DocumentReceivedFlowClient>(event.id.uuid().to_string())
                .run(Json(event))
                .send()
                .await?;
            self.0.handed_off(accepted, &event).await;
        }
        // The parent never awaits its consumers.
        Ok(())
    }
}

#[restate_sdk::workflow]
impl DocumentReceivedFlow {
    #[handler]
    async fn run(
        &self,
        ctx: WorkflowContext<'_>,
        event: Json<DocumentReceived>,
    ) -> HandlerResult<()> {
        let event = event.into_inner();
        let consumer = self.0.consumer.clone();
        let deps = &self.0;
        let policy = RunRetryPolicy::new()
            .max_attempts(self.0.attempts)
            .initial_delay(Duration::from_millis(100))
            .exponentiation_factor(2.0)
            .max_delay(Duration::from_secs(1));
        ctx.run(|| async move {
            let outcome = tokio::task::spawn_blocking(move || consumer.consume(&event))
                .await
                .map_err(|_| TerminalError::new("consumer panicked"))?;
            match outcome {
                Ok(()) => {
                    deps.effect_done(&event).await;
                    Ok(())
                }
                Err(e) if e.is_retried() => Err(HandlerError::from(e)),
                Err(_) => Err(TerminalError::new("consumer refused the handoff").into()),
            }
        })
        .name("consume")
        .retry_policy(policy)
        .await?;
        Ok(())
    }
}

async fn worker(args: &Args) -> Result<(), String> {
    let deps = Arc::new(args.deps()?);
    if deps.variant == Variant::V2Versioned {
        return Err(
            "Restate versions by deployment: run v2 on a new endpoint and register it".into(),
        );
    }
    let endpoint = Endpoint::builder()
        .bind(IntakeFlow(deps.clone()))
        .bind(DocumentReceivedFlow(deps))
        .build();
    let listener = tokio::net::TcpListener::bind(args.get("listen")?)
        .await
        .map_err(|e| e.to_string())?;
    announce(format_args!(
        "READY {}",
        listener.local_addr().map_err(|e| e.to_string())?
    ));
    HttpServer::new(endpoint).serve(listener).await;
    Ok(())
}

fn http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())
}

async fn register(admin: &str, endpoint: &str) -> Result<(), String> {
    let response = http()?
        .post(format!("{admin}/deployments"))
        .json(&json!({ "uri": endpoint }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("registration failed: {status} {body}"));
    }
    announce(format_args!(
        "REGISTERED {}",
        body["id"].as_str().unwrap_or("?")
    ));
    Ok(())
}

const PROGRESS_COLUMNS: &str = "target_service_key, status, completion_result";
// restate-server 1.8.2's sys_invocation has no last-failure columns; failures are in its log.
const DIAGNOSE_COLUMNS: &str =
    "target, status, completion_result, pinned_deployment_id, journal_commands_size";

/// The Application ports over the server's ingress and admin APIs.
struct RestateIntakes {
    ingress: ReqwestClient,
    admin: String,
    http: reqwest::Client,
    runtime: tokio::runtime::Runtime,
}

impl RestateIntakes {
    fn connect(args: &Args) -> Result<Self, String> {
        let ingress = args
            .get("ingress")?
            .parse()
            .map_err(|_| "invalid --ingress")?;
        let runtime = runtime(false)?;
        let http = http()?;
        let ingress = {
            let _guard = runtime.enter();
            ReqwestClient::new(ingress, http.clone()).map_err(|e| e.to_string())?
        };
        Ok(Self {
            ingress,
            admin: args.get("admin")?.to_owned(),
            http,
            runtime,
        })
    }

    async fn invocations(&self, intake: &Intake, columns: &str) -> Result<Vec<Value>, String> {
        let keys: Vec<String> = std::iter::once(intake.id().uuid())
            .chain(intake.document_received().map(|e| e.id.uuid()))
            .map(|uuid| format!("'{uuid}'"))
            .collect();
        let query = format!(
            "SELECT {columns} FROM sys_invocation WHERE target_service_key IN ({}) AND target_handler_name = 'run'",
            keys.join(", ")
        );
        let response = self
            .http
            .post(format!("{}/query", self.admin))
            .header("accept", "application/json")
            .json(&json!({ "query": query }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status();
        let mut body: Value = response.json().await.map_err(|e| e.to_string())?;
        match body.get_mut("rows").map(Value::take) {
            Some(Value::Array(rows)) if status.is_success() => Ok(rows),
            _ => Err(format!("query failed: {status} {body}")),
        }
    }
}

impl IntakeWorkflow for RestateIntakes {
    fn accept(&self, intake: &Intake) -> Result<Acceptance, AcceptError> {
        let client = IntakeFlowIngressClient::from_client(
            self.ingress.clone(),
            intake.id().uuid().to_string(),
        );
        let sent = self
            .runtime
            .block_on(client.run(Json(intake.clone())).send());
        match sent {
            Ok(response) => Ok(match response.send_status() {
                SendStatus::Accepted => Acceptance::Accepted,
                SendStatus::PreviouslyAccepted => Acceptance::AlreadyAccepted,
            }),
            Err(_) => Err(AcceptError::Uncertain),
        }
    }
}

impl FanOutProgress for RestateIntakes {
    fn progress(&self, intake: &Intake) -> Result<Progress, AcceptError> {
        let rows = self
            .runtime
            .block_on(self.invocations(intake, PROGRESS_COLUMNS))
            .map_err(|_| AcceptError::Unavailable)?;
        Ok(Progress::new(intake, |uuid| {
            let key = uuid.to_string();
            rows.iter()
                .find(|r| r["target_service_key"] == key.as_str())
                .map_or(RunState::Absent, |r| {
                    match (r["status"].as_str(), r["completion_result"].as_str()) {
                        (Some("completed"), Some("success")) => RunState::Succeeded,
                        (Some("completed"), _) => RunState::Failed,
                        _ => RunState::Unfinished,
                    }
                })
        }))
    }
}
