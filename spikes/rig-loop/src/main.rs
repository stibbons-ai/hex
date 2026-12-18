//! Runs one Conversation to its final answer against an Anthropic-format
//! peer, resuming from `--state`. Synthetic tools append each execution to
//! `--effects`. `RIG_LOOP_HALT=assistant:N|result:N|effect:N` aborts the
//! process right after the Nth such step of this run, for crash tests.

use rig_core::providers::anthropic::AnthropicConfig;
use rig_loop::agent::{self, Limits, LoopError, ToolInfraError, ToolRunner, ToolSpec};
use rig_loop::rig_anthropic::RigAnthropic;
use rig_loop::transcript::{Entry, JsonFileStore, ToolCall, ToolOutcome, TranscriptStore};
use serde_json::json;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

/// Aborts after the `count`th step of `kind`: a real termination, no cleanup.
struct Halt {
    kind: String,
    count: usize,
}

impl Halt {
    fn from_env() -> Option<Self> {
        let spec = std::env::var("RIG_LOOP_HALT").ok()?;
        let (kind, count) = spec.split_once(':')?;
        Some(Self {
            kind: kind.to_owned(),
            count: count.parse().ok()?,
        })
    }

    fn step(halt: &mut Option<Self>, kind: &str) {
        if let Some(h) = halt.as_mut().filter(|h| h.kind == kind) {
            h.count -= 1;
            if h.count == 0 {
                std::process::abort();
            }
        }
    }
}

struct HaltingStore {
    inner: JsonFileStore,
    halt: Option<Halt>,
}

impl TranscriptStore for HaltingStore {
    fn load(&self) -> io::Result<Vec<Entry>> {
        self.inner.load()
    }

    fn append(&mut self, entry: Entry) -> io::Result<()> {
        let kind = match &entry {
            Entry::Assistant(_) => "assistant",
            Entry::ToolResult(_) => "result",
            Entry::User { .. } => "user",
        };
        self.inner.append(entry)?;
        Halt::step(&mut self.halt, kind);
        Ok(())
    }
}

/// Synthetic tools; the effects file is their observable side effect.
struct SpikeTools {
    specs: Vec<ToolSpec>,
    effects: PathBuf,
    halt: Option<Halt>,
}

impl ToolRunner for SpikeTools {
    fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    fn run(&mut self, call: &ToolCall) -> Result<ToolOutcome, ToolInfraError> {
        let infra = || ToolInfraError {
            tool: call.name.clone(),
        };
        let mut effects = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.effects)
            .map_err(|_| infra())?;
        writeln!(effects, "{} {} {}", call.id, call.name, call.arguments).map_err(|_| infra())?;
        effects.sync_all().map_err(|_| infra())?;
        Halt::step(&mut self.halt, "effect");
        let arg = |name: &str| {
            call.arguments
                .get(name)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned()
        };
        match call.name.as_str() {
            "lookup" if arg("key") == "missing" => {
                Ok(ToolOutcome::Failed("no record for this key".into()))
            }
            "lookup" => Ok(ToolOutcome::Succeeded(format!("{}=1", arg("key")))),
            "record_note" => Ok(ToolOutcome::Succeeded("noted".into())),
            "explode" => Err(infra()),
            _ => Ok(ToolOutcome::Failed("unknown tool".into())),
        }
    }
}

fn specs() -> Vec<ToolSpec> {
    let string_arg = |name: &str| json!({"type": "object", "properties": {name: {"type": "string"}}, "required": [name]});
    vec![
        ToolSpec {
            name: "lookup",
            description: "Read a synthetic record",
            parameters: string_arg("key"),
        },
        ToolSpec {
            name: "record_note",
            description: "Append a synthetic note",
            parameters: string_arg("text"),
        },
        ToolSpec {
            name: "explode",
            description: "Fail as infrastructure",
            parameters: json!({"type": "object"}),
        },
    ]
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (mut state, mut effects, mut base_url, mut prompt) = (None, None, None, None);
    let mut limits = Limits {
        max_model_calls: 8,
        max_tool_calls: 16,
    };
    while let (Some(flag), Some(value)) = (args.next(), args.next()) {
        match flag.as_str() {
            "--state" => state = Some(PathBuf::from(value)),
            "--effects" => effects = Some(PathBuf::from(value)),
            "--base-url" => base_url = Some(value),
            "--prompt" => prompt = Some(value),
            "--max-model-calls" => limits.max_model_calls = value.parse().unwrap_or(0),
            _ => {
                eprintln!("unknown flag {flag}");
                return ExitCode::from(2);
            }
        }
    }
    let (Some(state), Some(effects), Some(base_url), Some(prompt)) =
        (state, effects, base_url, prompt)
    else {
        eprintln!(
            "usage: rig-loop --state FILE --effects FILE --base-url URL --prompt TEXT [--max-model-calls N]"
        );
        return ExitCode::from(2);
    };
    let mut store = HaltingStore {
        inner: JsonFileStore::new(state),
        halt: Halt::from_env(),
    };
    let mut tools = SpikeTools {
        specs: specs(),
        effects,
        halt: Halt::from_env(),
    };
    // Synthetic credential: the spike only talks to loopback peers.
    let config = AnthropicConfig::new("synthetic-not-a-key").with_base_url(&base_url);
    let model = match RigAnthropic::new(config, "spike-model", Duration::from_secs(5)) {
        Ok(model) => model,
        Err(error) => {
            eprintln!("runtime: {}", error.kind());
            return ExitCode::FAILURE;
        }
    };
    let result = (|| {
        if store.load().map_err(LoopError::Store)?.is_empty() {
            store
                .append(Entry::User { text: prompt })
                .map_err(LoopError::Store)?;
        }
        agent::run(&mut store, &model, &mut tools, limits)
    })();
    match result {
        Ok(answer) => {
            println!("{answer}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
