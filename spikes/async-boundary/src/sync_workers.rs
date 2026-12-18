//! Alternative A: a fixed set of OS threads doing blocking `std::net` I/O.
//!
//! Deadlines are socket timeouts recomputed before every blocking step. Cancellation and
//! shutdown call `shutdown(2)` on a clone of the call's socket, which wakes the worker blocked
//! in `read`. A step without a socket to shut down (the connect itself) is bounded only by
//! its deadline.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{
    Boundary, Call, Failure, MAX_RESPONSE, Outcome, Refused, deadline_after, parse_response,
};

pub struct SyncWorkers {
    /// Admitted, unfinished calls; never more than there are workers.
    admitted: Arc<Mutex<Vec<Arc<Slot>>>>,
    jobs: mpsc::Sender<Job>,
    workers: Vec<JoinHandle<()>>,
}

struct Job {
    slot: Arc<Slot>,
    request: String,
    deadline: Instant,
    reply: mpsc::Sender<Outcome>,
}

/// A call's stop reason and, while it runs, a clone of its socket.
#[derive(Default)]
struct Slot(Mutex<SlotState>);

#[derive(Default)]
struct SlotState {
    stopped: Option<Failure>,
    socket: Option<TcpStream>,
}

impl Slot {
    fn stop(&self, why: Failure) {
        let mut state = self.0.lock().unwrap();
        state.stopped.get_or_insert(why);
        if let Some(socket) = &state.socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    /// Registers the socket unless the call was already stopped.
    fn attach(&self, socket: &TcpStream) -> Result<(), Failure> {
        let mut state = self.0.lock().unwrap();
        if let Some(why) = state.stopped {
            return Err(why);
        }
        state.socket = Some(socket.try_clone().map_err(|e| Failure::Io(e.kind()))?);
        Ok(())
    }

    /// Closes the socket clone; a stop reason wins over whatever the I/O returned.
    fn finish(&self, outcome: Outcome) -> Outcome {
        let mut state = self.0.lock().unwrap();
        state.socket = None;
        state.stopped.map_or(outcome, Err)
    }
}

impl SyncWorkers {
    /// Starts exactly `capacity` worker threads.
    pub fn new(peer: SocketAddr, capacity: usize) -> io::Result<Self> {
        let (jobs, queue) = mpsc::channel::<Job>();
        let queue = Arc::new(Mutex::new(queue));
        let admitted = Arc::new(Mutex::new(Vec::with_capacity(capacity)));
        let workers = (0..capacity)
            .map(|i| {
                let queue = Arc::clone(&queue);
                let admitted = Arc::clone(&admitted);
                thread::Builder::new()
                    .name(format!("sync-worker-{i}"))
                    .spawn(move || work(peer, &queue, &admitted))
            })
            .collect::<io::Result<_>>()?;
        Ok(Self {
            admitted,
            jobs,
            workers,
        })
    }
}

fn work(peer: SocketAddr, queue: &Mutex<mpsc::Receiver<Job>>, admitted: &Mutex<Vec<Arc<Slot>>>) {
    loop {
        // A separate statement: in `while let` the guard would stay locked during the exchange.
        let next = queue.lock().unwrap().recv();
        // Ends once `shutdown` drops the sender.
        let Ok(job) = next else { return };
        let outcome = job.slot.finish(exchange(peer, &job));
        admitted
            .lock()
            .unwrap()
            .retain(|slot| !Arc::ptr_eq(slot, &job.slot));
        let _ = job.reply.send(outcome);
    }
}

fn exchange(peer: SocketAddr, job: &Job) -> Outcome {
    let remaining = || {
        let left = job.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(Failure::Timeout)
        } else {
            Ok(left)
        }
    };
    let mut socket = TcpStream::connect_timeout(&peer, remaining()?).map_err(io_failure)?;
    job.slot.attach(&socket)?;
    socket
        .set_write_timeout(Some(remaining()?))
        .map_err(io_failure)?;
    socket
        .write_all(job.request.as_bytes())
        .map_err(io_failure)?;
    let mut buf = [0; MAX_RESPONSE];
    let mut len = 0;
    while len < MAX_RESPONSE && !buf[..len].ends_with(b"\n") {
        socket
            .set_read_timeout(Some(remaining()?))
            .map_err(io_failure)?;
        let n = socket.read(&mut buf[len..]).map_err(io_failure)?;
        if n == 0 {
            break;
        }
        len += n;
    }
    parse_response(&buf[..len])
}

fn io_failure(e: io::Error) -> Failure {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Failure::Timeout,
        kind => Failure::Io(kind),
    }
}

impl Boundary for SyncWorkers {
    fn submit(&self, request: &str, deadline: Duration) -> Result<Call, Refused> {
        let deadline = deadline_after(deadline)?;
        let slot = Arc::new(Slot::default());
        {
            let mut admitted = self.admitted.lock().unwrap();
            if admitted.len() >= self.workers.len() {
                return Err(Refused::Busy);
            }
            admitted.push(Arc::clone(&slot));
        }
        let (reply, outcome) = mpsc::channel();
        let job = Job {
            slot: Arc::clone(&slot),
            request: format!("{request}\n"),
            deadline,
            reply,
        };
        // Workers outlive `self`, so the queue is open; admission keeps it at most `capacity` long.
        self.jobs.send(job).expect("workers run until shutdown");
        Ok(Call::new(outcome, move || slot.stop(Failure::Cancelled)))
    }

    fn shutdown(self) {
        for slot in self.admitted.lock().unwrap().iter() {
            slot.stop(Failure::Shutdown);
        }
        drop(self.jobs);
        for worker in self.workers {
            worker.join().expect("worker panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;
    use crate::watchdog::watchdog;

    /// A call stopped before its worker attaches the socket (cancelled or shut down while
    /// queued) connects once, then closes without sending and reports the stop.
    #[test]
    fn stopped_before_attach_closes_without_sending() {
        watchdog(stopped_before_attach_closes_without_sending_body);
    }

    fn stopped_before_attach_closes_without_sending_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        for why in [Failure::Cancelled, Failure::Shutdown] {
            let (reply, _outcome) = mpsc::channel();
            let job = Job {
                slot: Arc::default(),
                request: "stall q\n".into(),
                // Without the stop check this ends in `Timeout` after 5 s, not in a hang.
                deadline: Instant::now() + Duration::from_secs(5),
                reply,
            };
            job.slot.stop(why);
            assert_eq!(exchange(listener.local_addr().unwrap(), &job), Err(why));
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut sent = Vec::new();
            conn.read_to_end(&mut sent).unwrap();
            assert!(sent.is_empty(), "sent {sent:?}");
        }
    }

    /// `shutdown` returns only after every worker ended, though each held a call on a silent
    /// peer: the workers' references to the registry are already dropped by then.
    #[test]
    fn shutdown_joins_every_worker() {
        watchdog(shutdown_joins_every_worker_body);
    }

    fn shutdown_joins_every_worker_body() {
        // Accepts into its backlog and never answers, like a stalled peer.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let boundary = SyncWorkers::new(listener.local_addr().unwrap(), 2).unwrap();
        let calls =
            ["stall r", "stall s"].map(|r| boundary.submit(r, Duration::from_secs(5)).unwrap());
        // Both workers connected; the open connections keep them blocked in `read`.
        let _held: Vec<_> = calls.iter().map(|_| listener.accept().unwrap()).collect();
        let workers_alive = Arc::downgrade(&boundary.admitted);
        boundary.shutdown();
        assert!(
            workers_alive.upgrade().is_none(),
            "a worker still runs after shutdown"
        );
        for call in calls {
            assert_eq!(call.wait(), Err(Failure::Shutdown));
        }
    }
}
