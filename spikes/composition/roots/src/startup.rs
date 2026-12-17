//! The asynchronous startup both roots await before any synchronous use, and the minimal
//! executor that awaits it.

use std::fmt;
use std::fs;
use std::future::{Future, poll_fn};
use std::path::Path;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use composition_spike_inner::domain::UtcOffset;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupError {
    SettingsUnreadable,
    SettingsInvalid,
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SettingsUnreadable => "settings unreadable",
            Self::SettingsInvalid => "settings invalid",
        })
    }
}

struct Load {
    result: Option<Result<UtcOffset, StartupError>>,
    waker: Option<Waker>,
}

/// Loads the configured time zone offset from a local settings file (`utc_offset_minutes = 60`).
/// The read runs on a helper thread that wakes the awaiting task when it finishes.
pub fn load_utc_offset(
    path: &Path,
) -> impl Future<Output = Result<UtcOffset, StartupError>> + use<> {
    let path = path.to_owned();
    let state = Arc::new(Mutex::new(Load {
        result: None,
        waker: None,
    }));
    let reader = Arc::clone(&state);
    thread::spawn(move || {
        let result = fs::read_to_string(&path)
            .map_err(|_| StartupError::SettingsUnreadable)
            .and_then(|text| parse_utc_offset(&text));
        let mut load = reader.lock().unwrap();
        load.result = Some(result);
        if let Some(waker) = load.waker.take() {
            waker.wake();
        }
    });
    poll_fn(move |cx| {
        let mut load = state.lock().unwrap();
        match load.result.take() {
            Some(result) => Poll::Ready(result),
            None => {
                load.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    })
}

fn parse_utc_offset(text: &str) -> Result<UtcOffset, StartupError> {
    let minutes = text
        .trim()
        .strip_prefix("utc_offset_minutes")
        .and_then(|rest| rest.trim_start().strip_prefix('='))
        .and_then(|value| value.trim().parse().ok())
        .ok_or(StartupError::SettingsInvalid)?;
    UtcOffset::from_minutes(minutes).map_err(|_| StartupError::SettingsInvalid)
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// shortcut: a park/unpark executor so the spike selects no async runtime; V1's runtime is a
/// separate spike.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}
