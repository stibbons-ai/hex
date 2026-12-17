//! The same probes against both alternatives, over loopback TCP to a peer that really withholds
//! its response. Waits synchronize on peer events, never on sleeps.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use async_boundary::isolated_runtime::IsolatedRuntime;
use async_boundary::sync_workers::SyncWorkers;
use async_boundary::{Boundary, Failure, Refused};

/// Upper bound for anything that should be prompt; only reached when a probe fails.
const PROMPT: Duration = Duration::from_secs(5);
/// Deadline for calls that must end some other way first.
const LONG: Duration = Duration::from_secs(60);
/// Bound on a whole probe, setup and shutdown included, well below `LONG`.
const WATCHDOG: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    /// The peer read `stall <id>` and withholds its response.
    Stalled(String),
    /// The client side of a stalled connection closed.
    Closed(String),
}

/// Loopback peer: answers `ok <id>` with `done <id>`, never answers `stall <id>`.
struct Peer {
    addr: SocketAddr,
    events: Receiver<Event>,
}

impl Peer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, events) = mpsc::channel();
        // Test fixture threads; they end with the connections or the test process.
        thread::spawn(move || {
            for conn in listener.incoming() {
                let tx = tx.clone();
                thread::spawn(move || serve(conn.unwrap(), &tx));
            }
        });
        Self { addr, events }
    }

    /// The next `n` events, in any order.
    fn expect(&self, mut want: Vec<Event>) {
        let mut got: Vec<Event> = (0..want.len())
            .map(|_| self.events.recv_timeout(PROMPT).expect("peer event"))
            .collect();
        got.sort();
        want.sort();
        assert_eq!(got, want);
    }

    fn expect_quiet(&self) {
        assert_eq!(
            self.events.try_recv().err(),
            Some(mpsc::TryRecvError::Empty)
        );
    }
}

fn serve(conn: TcpStream, events: &Sender<Event>) {
    let mut reader = BufReader::new(&conn);
    let mut line = String::new();
    // A call stopped before it sent its request closes without a full line.
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let Some(request) = line.strip_suffix('\n').and_then(|l| l.split_once(' ')) else {
        return;
    };
    // Sends may outlive the probe that stopped listening; those events are dropped.
    match request {
        ("ok", id) => writeln!(&conn, "done {id}").unwrap(),
        ("stall", id) => {
            let _ = events.send(Event::Stalled(id.into()));
            // Blocks until the client closes or resets the connection.
            let _ = reader.read_to_end(&mut Vec::new());
            let _ = events.send(Event::Closed(id.into()));
        }
        other => panic!("unexpected request {other:?}"),
    }
}

fn stalled(id: &str) -> Event {
    Event::Stalled(id.into())
}

fn closed(id: &str) -> Event {
    Event::Closed(id.into())
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let value = f();
    (value, start.elapsed())
}

/// Runs `probe` on its own thread and fails, rather than hangs, once it exceeds `WATCHDOG`.
/// A probe panic is re-raised here. On timeout the probe thread is left behind; the failing test
/// process ends it.
fn watchdog(probe: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    let thread = thread::spawn(move || {
        probe();
        let _ = done.send(());
    });
    match finished.recv_timeout(WATCHDOG) {
        Ok(()) => thread.join().unwrap(),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(thread.join().unwrap_err())
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("probe still running after {WATCHDOG:?}"),
    }
}

fn report(kind: &str, probe: &str, what: &str, elapsed: Duration) {
    eprintln!("{kind:<17} {probe:<12} {what:<36} {elapsed:>10.3?}");
    assert!(elapsed < PROMPT, "{kind} {probe}: {what} took {elapsed:?}");
}

/// Capacity 2: one stalled call, one fast call that finishes meanwhile, a second stall fills
/// capacity, the next submit is refused, and shutdown ends both stalled calls.
fn progress_backpressure_shutdown<B: Boundary>(
    kind: &str,
    new: fn(SocketAddr, usize) -> io::Result<B>,
) {
    let peer = Peer::start();
    let boundary = new(peer.addr, 2).unwrap();

    let a = boundary.submit("stall a", LONG).unwrap();
    peer.expect(vec![stalled("a")]);
    let (fast, elapsed) = timed(|| boundary.submit("ok b", PROMPT).unwrap().wait());
    assert_eq!(fast, Ok("done b".into()));
    report(kind, "progress", "ok b while a stalled", elapsed);
    peer.expect_quiet(); // a is still withheld and open

    let c = boundary.submit("stall c", LONG).unwrap();
    peer.expect(vec![stalled("c")]);
    let (refused, elapsed) = timed(|| boundary.submit("ok d", PROMPT).err());
    assert_eq!(refused, Some(Refused::Busy));
    report(
        kind,
        "backpressure",
        "submit at capacity 2/2 refused",
        elapsed,
    );

    let ((), elapsed) = timed(|| boundary.shutdown());
    report(kind, "shutdown", "2 stalled calls, workers joined", elapsed);
    assert_eq!(a.wait(), Err(Failure::Shutdown));
    assert_eq!(c.wait(), Err(Failure::Shutdown));
    peer.expect(vec![closed("a"), closed("c")]);
}

/// Capacity 1: a stalled call times out, its socket closes and the slot serves the next call.
fn deadline<B: Boundary>(kind: &str, new: fn(SocketAddr, usize) -> io::Result<B>) {
    let peer = Peer::start();
    let boundary = new(peer.addr, 1).unwrap();
    let budget = Duration::from_millis(300);

    let (outcome, elapsed) = timed(|| boundary.submit("stall t", budget).unwrap().wait());
    assert_eq!(outcome, Err(Failure::Timeout));
    assert!(elapsed >= budget, "timed out early: {elapsed:?}");
    report(kind, "deadline", "stall t, 300 ms budget", elapsed);
    peer.expect(vec![stalled("t"), closed("t")]);
    assert_eq!(
        boundary.submit("ok u", PROMPT).unwrap().wait(),
        Ok("done u".into())
    );
    boundary.shutdown();
}

/// Capacity 1: cancelling a stalled call ends it well before its deadline, closes its socket
/// and frees the slot.
fn cancellation<B: Boundary>(kind: &str, new: fn(SocketAddr, usize) -> io::Result<B>) {
    let peer = Peer::start();
    let boundary = new(peer.addr, 1).unwrap();

    let call = boundary.submit("stall x", LONG).unwrap();
    peer.expect(vec![stalled("x")]);
    peer.expect_quiet();
    assert_eq!(boundary.submit("ok y", PROMPT).err(), Some(Refused::Busy));
    let canceller = call.canceller();
    let (outcome, elapsed) = timed(|| {
        canceller.cancel();
        call.wait()
    });
    assert_eq!(outcome, Err(Failure::Cancelled));
    report(kind, "cancel", "stall x, 60 s budget", elapsed);
    peer.expect(vec![closed("x")]);
    assert_eq!(
        boundary.submit("ok y", PROMPT).unwrap().wait(),
        Ok("done y".into())
    );
    boundary.shutdown();
}

/// Capacity 1: a call cancelled, or shut down, right after `submit` ends with that stop and
/// frees its slot, wherever the stop lands: before a worker or task picks the call up, before
/// it connects or while the peer holds it. Which one is up to the scheduler; the deterministic
/// pre-start checks are unit tests next to each alternative.
fn immediate_stop<B: Boundary>(kind: &str, new: fn(SocketAddr, usize) -> io::Result<B>) {
    let peer = Peer::start();
    let boundary = new(peer.addr, 1).unwrap();

    let (outcome, elapsed) = timed(|| {
        let call = boundary.submit("stall z", LONG).unwrap();
        call.canceller().cancel();
        call.wait()
    });
    assert_eq!(outcome, Err(Failure::Cancelled));
    report(
        kind,
        "cancel-now",
        "stall z, cancel right after submit",
        elapsed,
    );
    assert_eq!(
        boundary.submit("ok v", PROMPT).unwrap().wait(),
        Ok("done v".into())
    );

    let call = boundary.submit("stall w", LONG).unwrap();
    let ((), elapsed) = timed(|| boundary.shutdown());
    report(
        kind,
        "shutdown-now",
        "stall w, shutdown right after submit",
        elapsed,
    );
    assert_eq!(call.wait(), Err(Failure::Shutdown));
}

/// Capacity 1: a zero or unrepresentable deadline is refused before admission, so it neither
/// connects nor takes the slot.
fn invalid_deadline<B: Boundary>(kind: &str, new: fn(SocketAddr, usize) -> io::Result<B>) {
    // Accepts into its backlog and never answers, so every connection stays countable.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let boundary = new(listener.local_addr().unwrap(), 1).unwrap();

    for (name, budget) in [("ZERO", Duration::ZERO), ("MAX", Duration::MAX)] {
        let (refused, elapsed) = timed(|| boundary.submit("stall e", budget).err());
        assert_eq!(refused, Some(Refused::Deadline), "{name}");
        let what = format!("Duration::{name} refused");
        report(kind, "bad-deadline", &what, elapsed);
    }
    // The single slot is still free, and its call makes the only connection.
    let call = boundary.submit("stall f", LONG).unwrap();
    let (conn, _) = listener.accept().unwrap();
    conn.set_read_timeout(Some(PROMPT)).unwrap();
    let mut line = String::new();
    BufReader::new(&conn).read_line(&mut line).unwrap();
    assert_eq!(line, "stall f\n");
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().err().map(|e| e.kind()),
        Some(io::ErrorKind::WouldBlock)
    );
    call.canceller().cancel();
    assert_eq!(call.wait(), Err(Failure::Cancelled));
    boundary.shutdown();
}

macro_rules! probes {
    ($module:ident, $new:expr) => {
        mod $module {
            use super::*;
            const KIND: &str = stringify!($module);

            #[test]
            fn progress_backpressure_and_shutdown() {
                watchdog(|| progress_backpressure_shutdown(KIND, $new));
            }

            #[test]
            fn deadline_releases_the_slot() {
                watchdog(|| deadline(KIND, $new));
            }

            #[test]
            fn cancellation_releases_the_slot() {
                watchdog(|| cancellation(KIND, $new));
            }

            #[test]
            fn immediate_stop_releases_the_slot() {
                watchdog(|| immediate_stop(KIND, $new));
            }

            #[test]
            fn invalid_deadline_is_refused() {
                watchdog(|| invalid_deadline(KIND, $new));
            }
        }
    };
}

probes!(sync_workers, SyncWorkers::new);
probes!(isolated_runtime, IsolatedRuntime::new);
