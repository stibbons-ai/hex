//! The same probes against both alternatives, over loopback TCP to a peer that really withholds
//! its response. Waits synchronize on peer events, never on sleeps.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use async_boundary::isolated_runtime::IsolatedRuntime;
use async_boundary::sync_workers::SyncWorkers;
use async_boundary::{Boundary, Busy, Failure};

/// Upper bound for anything that should be prompt; only reached when a probe fails.
const PROMPT: Duration = Duration::from_secs(5);
/// Deadline for calls that must end some other way first.
const LONG: Duration = Duration::from_secs(60);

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
    reader.read_line(&mut line).unwrap();
    match line.trim_end().split_once(' ').unwrap() {
        ("ok", id) => writeln!(&conn, "done {id}").unwrap(),
        ("stall", id) => {
            events.send(Event::Stalled(id.into())).unwrap();
            // Blocks until the client closes or resets the connection.
            let _ = reader.read_to_end(&mut Vec::new());
            events.send(Event::Closed(id.into())).unwrap();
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
    assert_eq!(refused, Some(Busy));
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
    assert_eq!(boundary.submit("ok y", PROMPT).err(), Some(Busy));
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

macro_rules! probes {
    ($module:ident, $new:expr) => {
        mod $module {
            use super::*;
            const KIND: &str = stringify!($module);

            #[test]
            fn progress_backpressure_and_shutdown() {
                progress_backpressure_shutdown(KIND, $new);
            }

            #[test]
            fn deadline_releases_the_slot() {
                deadline(KIND, $new);
            }

            #[test]
            fn cancellation_releases_the_slot() {
                cancellation(KIND, $new);
            }
        }
    };
}

probes!(sync_workers, SyncWorkers::new);
probes!(isolated_runtime, IsolatedRuntime::new);
