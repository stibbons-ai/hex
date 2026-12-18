//! Engine-neutral Application side of the spike: typed IDs, the `RunControl` port and the
//! `retry_workflow` tool. Synchronous; no engine, runtime or model client types. The agent
//! loop itself is #82's `rig_loop::agent::run`, used unchanged.

use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use rig_loop::agent::{ToolInfraError, ToolRunner, ToolSpec};
use rig_loop::transcript::{ToolCall, ToolOutcome};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A UUID with a fixed type prefix: `<prefix>_<canonical UUID>` in text and serde, rejected
/// with a missing or wrong prefix.
macro_rules! prefixed_id {
    ($name:ident, $prefix:literal) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(Uuid);

        impl $name {
            pub fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            pub fn uuid(&self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($prefix, "_{}"), self.0.hyphenated())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self)
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;

            fn from_str(s: &str) -> Result<Self, InvalidId> {
                let uuid = s
                    .strip_prefix(concat!($prefix, "_"))
                    .and_then(|rest| Uuid::try_parse(rest).ok())
                    .ok_or(InvalidId)?;
                // Only the canonical lowercase hyphenated form round-trips.
                let id = Self(uuid);
                (id.to_string() == s).then_some(id).ok_or(InvalidId)
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidId;

            fn try_from(s: String) -> Result<Self, InvalidId> {
                s.parse()
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.to_string()
            }
        }
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidId;

impl fmt::Display for InvalidId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid ID")
    }
}

prefixed_id!(ConversationId, "cnv");
prefixed_id!(RunId, "run");
prefixed_id!(OperationId, "op");

/// Fixed namespace of operation identities (UUIDv5).
const OPERATION_NAMESPACE: Uuid = Uuid::from_u128(0x6b1f_3c2e_83d0_4c8a_9a51_0e2d_7f44_a983);

impl OperationId {
    /// The stable identity of one tool call: the Conversation's 16 UUID bytes, then the
    /// provider's call id. The fixed-length prefix keeps the input unambiguous.
    pub fn of_call(conversation: ConversationId, call_id: &str) -> Self {
        let mut input = conversation.uuid().as_bytes().to_vec();
        input.extend_from_slice(call_id.as_bytes());
        Self(Uuid::new_v5(&OPERATION_NAMESPACE, &input))
    }
}

/// The input of one Conversation workflow: its identity and the user's root message.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conversation {
    pub id: ConversationId,
    pub prompt: String,
}

/// A new Run of the same work as a failed Run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryRun {
    pub failed: RunId,
    pub retry: RunId,
    /// 1 is the work's first Run.
    pub attempt: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryOutcome {
    /// The operation's retry Run: created now, or already created by an earlier call
    /// with the same operation identity.
    Started(RetryRun),
    /// No failed Run with this ID.
    NotRetryable,
    /// The operation identity already retried another Run; nothing was created.
    OperationReused { retried: RunId },
}

/// The effect owner could not be reached or did not commit.
#[derive(Debug)]
pub struct ControlUnavailable;

/// The control port `retry_workflow` calls. One operation identity creates at most one
/// retry Run, however often it is called.
pub trait RunControl {
    fn retry(
        &self,
        operation: OperationId,
        failed: RunId,
    ) -> Result<RetryOutcome, ControlUnavailable>;
}

pub const RETRY_WORKFLOW: &str = "retry_workflow";

pub static TOOL_SPECS: LazyLock<Vec<ToolSpec>> = LazyLock::new(|| {
    vec![ToolSpec {
        name: RETRY_WORKFLOW,
        description: "Retry one failed Run, identified by its Run ID, once the user explicitly asked for it",
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"run_id": {"type": "string"}},
            "required": ["run_id"]
        }),
    }]
});

/// The Conversation's only tool. Business failures go back to the model as failed results;
/// an unavailable control store is an infrastructure failure for the workflow.
pub struct RetryWorkflowTool<'a> {
    pub conversation: ConversationId,
    pub control: &'a dyn RunControl,
}

impl ToolRunner for RetryWorkflowTool<'_> {
    fn specs(&self) -> &[ToolSpec] {
        &TOOL_SPECS
    }

    fn run(&mut self, call: &ToolCall) -> Result<ToolOutcome, ToolInfraError> {
        if call.name != RETRY_WORKFLOW {
            return Ok(ToolOutcome::Failed("unknown tool".into()));
        }
        let Some(failed) = call.arguments["run_id"]
            .as_str()
            .and_then(|s| s.parse::<RunId>().ok())
        else {
            return Ok(ToolOutcome::Failed("run_id must be a Run ID".into()));
        };
        let operation = OperationId::of_call(self.conversation, &call.id);
        match self.control.retry(operation, failed) {
            Ok(RetryOutcome::Started(run)) => Ok(ToolOutcome::Succeeded(
                serde_json::to_string(&run).expect("serializable"),
            )),
            Ok(RetryOutcome::NotRetryable) => {
                Ok(ToolOutcome::Failed(format!("{failed} is not a failed Run")))
            }
            Ok(RetryOutcome::OperationReused { retried }) => Ok(ToolOutcome::Failed(format!(
                "call {} already retried {retried}; {failed} was not retried",
                call.id
            ))),
            Err(ControlUnavailable) => Err(ToolInfraError {
                tool: call.name.clone(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_reject_other_prefixes() {
        let run = RunId::from_uuid(Uuid::now_v7());
        assert_eq!(run.to_string().parse::<RunId>(), Ok(run));
        let text = run.to_string();
        assert_eq!(
            text.replacen("run_", "cnv_", 1).parse::<RunId>(),
            Err(InvalidId)
        );
        assert_eq!(text.to_uppercase().parse::<RunId>(), Err(InvalidId));
        assert_eq!(run.uuid().to_string().parse::<RunId>(), Err(InvalidId));
    }

    #[test]
    fn operation_identity_is_stable_per_conversation_and_call() {
        let a = ConversationId::from_uuid(Uuid::from_u128(1));
        let b = ConversationId::from_uuid(Uuid::from_u128(2));
        assert_eq!(
            OperationId::of_call(a, "toolu_1"),
            OperationId::of_call(a, "toolu_1")
        );
        assert_ne!(
            OperationId::of_call(a, "toolu_1"),
            OperationId::of_call(a, "toolu_2")
        );
        assert_ne!(
            OperationId::of_call(a, "toolu_1"),
            OperationId::of_call(b, "toolu_1")
        );
    }
}
