//! Alternative B: one current-thread Tokio runtime on a dedicated OS thread.
//!
//! Synchronous callers never enter the runtime: they spawn onto its handle and block on a
//! std channel. A semaphore bounds admitted tasks. Deadline and cancellation race the exchange
//! in `select!`, which drops the losing future and with it the socket. Shutdown drops the
//! runtime on its own thread, which drops every task at its current `.await`, then joins that
//! thread. Nothing here uses `spawn_blocking`, so the runtime's blocking pool stays empty and
//! dropping the runtime has no blocking work to wait for.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::runtime;
use tokio::sync::{Notify, Semaphore, oneshot};
use tokio::time::{Instant, timeout_at};

use crate::{Boundary, Busy, Call, Failure, MAX_RESPONSE, Outcome, parse_response};

pub struct IsolatedRuntime {
    peer: SocketAddr,
    handle: runtime::Handle,
    permits: Arc<Semaphore>,
    stop: oneshot::Sender<()>,
    thread: JoinHandle<()>,
}

impl IsolatedRuntime {
    /// Starts the runtime thread; at most `capacity` calls run at once.
    pub fn new(peer: SocketAddr, capacity: usize) -> io::Result<Self> {
        let runtime = runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        let handle = runtime.handle().clone();
        let (stop, stopped) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("isolated-runtime".into())
            .spawn(move || {
                // Also returns when `stop` is dropped; dropping the runtime drops every task.
                let _ = runtime.block_on(stopped);
            })?;
        Ok(Self {
            peer,
            handle,
            permits: Arc::new(Semaphore::new(capacity)),
            stop,
            thread,
        })
    }
}

async fn exchange(peer: SocketAddr, request: &str) -> Outcome {
    let io = |e: io::Error| Failure::Io(e.kind());
    let mut socket = TcpStream::connect(peer).await.map_err(io)?;
    socket.write_all(request.as_bytes()).await.map_err(io)?;
    let mut response = Vec::new();
    let mut reader = BufReader::with_capacity(MAX_RESPONSE, socket).take(MAX_RESPONSE as u64);
    reader.read_until(b'\n', &mut response).await.map_err(io)?;
    parse_response(&response)
}

impl Boundary for IsolatedRuntime {
    fn submit(&self, request: &str, deadline: Duration) -> Result<Call, Busy> {
        let permit = Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| Busy)?;
        let deadline = Instant::now() + deadline;
        let request = format!("{request}\n");
        let peer = self.peer;
        let cancel = Arc::new(Notify::new());
        let cancelled = Arc::clone(&cancel);
        let (reply, outcome) = mpsc::channel();
        self.handle.spawn(async move {
            let outcome = tokio::select! {
                result = timeout_at(deadline, exchange(peer, &request)) => {
                    result.unwrap_or(Err(Failure::Timeout))
                }
                () = cancelled.notified() => Err(Failure::Cancelled),
            };
            // The exchange future, and its socket, are gone; free the slot before replying.
            drop(permit);
            let _ = reply.send(outcome);
        });
        // `notify_one` stores a permit, so a cancel before the task first runs still counts.
        Ok(Call::new(outcome, move || cancel.notify_one()))
    }

    fn shutdown(self) {
        let _ = self.stop.send(());
        self.thread.join().expect("runtime thread panicked");
    }
}
