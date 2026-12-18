//! Provider-neutral persisted Conversation state and its file store.

use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// One persisted step of a Conversation, in order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Entry {
    User { text: String },
    Assistant(AssistantTurn),
    ToolResult(ToolResult),
}

/// A model reply: what the loop decides on, plus the adapter's opaque
/// continuation data needed to send the turn back to the same provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTurn {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub continuation: Option<Continuation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    /// The provider's call id; also the tool's stable operation identity.
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Adapter-owned data, never read by the loop. `format` names the adapter
/// that can read `data`; any other adapter rebuilds the turn from the
/// neutral fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Continuation {
    pub format: String,
    pub data: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResult {
    pub call_id: String,
    pub name: String,
    pub outcome: ToolOutcome,
}

/// What the model reads back. A typed business failure is a result, not an
/// error of the loop.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", content = "output", rename_all = "snake_case")]
pub enum ToolOutcome {
    Succeeded(String),
    Failed(String),
}

pub trait TranscriptStore {
    fn load(&self) -> io::Result<Vec<Entry>>;
    /// Durably append one entry; returns only once it survives a crash.
    fn append(&mut self, entry: Entry) -> io::Result<()>;
}

/// The whole Conversation as one JSON file, replaced atomically per append.
/// shortcut: rewrites the file per step (O(n²) bytes), fine for a spike; a
/// real store appends rows in SQLite.
pub struct JsonFileStore {
    path: PathBuf,
}

impl JsonFileStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn write(&self, entries: &[Entry]) -> io::Result<()> {
        let tmp = self.path.with_extension("tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(entries)?)?;
        file.sync_all()?;
        fs::rename(&tmp, &self.path)?;
        let dir = self.path.parent().filter(|dir| !dir.as_os_str().is_empty());
        File::open(dir.unwrap_or(Path::new(".")))?.sync_all()
    }
}

impl TranscriptStore for JsonFileStore {
    fn load(&self) -> io::Result<Vec<Entry>> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn append(&mut self, entry: Entry) -> io::Result<()> {
        let mut entries = self.load()?;
        entries.push(entry);
        self.write(&entries)
    }
}
