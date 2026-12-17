//! Spike for #80: two ways to keep business logic synchronous while a peer stalls.
//!
//! Both alternatives expose the same synchronous [`Boundary`]: a caller submits one
//! request-line exchange with a loopback TCP peer and blocks on [`Call::wait`]. Admission is
//! bounded by a fixed capacity; a full boundary refuses with [`Busy`] instead of queueing.

pub mod isolated_runtime;
pub mod sync_workers;

use std::io;
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// Longest response line either alternative accepts, newline included.
pub const MAX_RESPONSE: usize = 1024;

/// Why a call ended without a response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The call's deadline passed first.
    Timeout,
    /// [`Canceller::cancel`] stopped it.
    Cancelled,
    /// [`Boundary::shutdown`] stopped it.
    Shutdown,
    /// The exchange failed; truncated or oversized responses are `UnexpectedEof`/`InvalidData`.
    Io(io::ErrorKind),
}

pub type Outcome = Result<String, Failure>;

/// Admission refused: every slot is taken.
#[derive(Debug, PartialEq, Eq)]
pub struct Busy;

pub trait Boundary {
    /// Starts one exchange of `request` (one line, no newline) or refuses at capacity.
    fn submit(&self, request: &str, deadline: Duration) -> Result<Call, Busy>;
    /// Stops in-flight calls, releases their sockets and returns once every worker ended.
    fn shutdown(self);
}

/// An admitted call. Its slot is released before [`Call::wait`] returns.
pub struct Call {
    outcome: mpsc::Receiver<Outcome>,
    canceller: Canceller,
}

impl Call {
    fn new(outcome: mpsc::Receiver<Outcome>, cancel: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            outcome,
            canceller: Canceller(Arc::new(cancel)),
        }
    }

    pub fn canceller(&self) -> Canceller {
        self.canceller.clone()
    }

    pub fn wait(self) -> Outcome {
        // A dropped sender means the runtime dropped the task during shutdown.
        self.outcome.recv().unwrap_or(Err(Failure::Shutdown))
    }
}

#[derive(Clone)]
pub struct Canceller(Arc<dyn Fn() + Send + Sync>);

impl Canceller {
    pub fn cancel(&self) {
        (self.0)()
    }
}

/// Parses one response line read with at most [`MAX_RESPONSE`] bytes.
fn parse_response(bytes: &[u8]) -> Outcome {
    match bytes.strip_suffix(b"\n") {
        Some(line) => {
            String::from_utf8(line.to_vec()).map_err(|_| Failure::Io(io::ErrorKind::InvalidData))
        }
        None if bytes.len() >= MAX_RESPONSE => Err(Failure::Io(io::ErrorKind::InvalidData)),
        None => Err(Failure::Io(io::ErrorKind::UnexpectedEof)),
    }
}
