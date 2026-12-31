//! The mail worker: scans INBOX on connecting, then waits with IDLE (or polls) and rescans,
//! accepting each delivery in turn. A delivery that fails is deferred, with a growing delay,
//! behind every other delivery, so a stalled or failing one cannot starve the rest. Lost
//! connections are retried with a growing delay as well. [`Stop`] ends it promptly, though
//! only once a name resolution or a connect attempt (at most `timeout_secs`) under way ends.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use hex_adapters::diagnose;
use hex_adapters::imap::ImapMailbox;
use hex_adapters::mail_transport::Stop;
use hex_application::{AcceptFailed, AcceptMail, InboxSession, MailError, Recorded};
use hex_domain::MailDelivery;

const RECONNECT_FIRST: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(5 * 60);
const DEFER_FIRST: Duration = Duration::from_secs(60);
const DEFER_MAX: Duration = Duration::from_secs(60 * 60);

/// A failed delivery is not tried again before `until`.
struct Deferral {
    until: Instant,
    delay: Duration,
}

/// Runs until `stop` is triggered.
pub(crate) fn watch(mailbox: &ImapMailbox<'_>, accept: &AcceptMail<'_>, stop: &Stop) {
    let mut deferred = HashMap::new();
    let mut reconnect = RECONNECT_FIRST;
    loop {
        let ended = match mailbox.open() {
            Ok(mut session) => serve(&mut session, accept, &mut deferred, &mut reconnect),
            Err(e) => Some(e),
        };
        match ended {
            Some(MailError::Stopped) => return,
            Some(e) => diagnose!("hex-server: mailbox: {e}; reconnecting in {reconnect:?}"),
            None => {}
        }
        if !stop.sleep(reconnect) {
            return;
        }
        reconnect = next_reconnect(reconnect);
    }
}

/// The wait before the reconnect after one that waited `delay`.
fn next_reconnect(delay: Duration) -> Duration {
    (delay * 2).min(RECONNECT_MAX)
}

/// The deferral of a delivery that failed again after `previous`, or for the first time.
fn next_deferral(previous: Option<Duration>) -> Duration {
    previous.map_or(DEFER_FIRST, |delay| (delay * 2).min(DEFER_MAX))
}

/// Accepts mail until the session ends, returning why unless that is already logged.
fn serve(
    session: &mut dyn InboxSession,
    accept: &AcceptMail<'_>,
    deferred: &mut HashMap<MailDelivery, Deferral>,
    reconnect: &mut Duration,
) -> Option<MailError> {
    loop {
        let mut listed = match session.list() {
            Ok(listed) => listed,
            Err(e) => return Some(e),
        };
        *reconnect = RECONNECT_FIRST;
        deferred.retain(|delivery, _| listed.iter().any(|l| l.delivery == *delivery));
        let now = Instant::now();
        listed.retain(|listed| {
            deferred
                .get(&listed.delivery)
                .is_none_or(|deferral| deferral.until <= now)
        });
        for listed in listed {
            let delivery = listed.delivery;
            match accept.accept(session, listed) {
                Ok(recorded) => {
                    deferred.remove(&delivery);
                    report(delivery, recorded);
                }
                // Refused while fetching, which spent the session: move it on the next one.
                Err(AcceptFailed::MoveUnconfirmed {
                    recorded,
                    cause: cause @ MailError::TooLarge { .. },
                }) => {
                    report(delivery, recorded);
                    diagnose!("hex-server: {delivery} is moved after reconnecting: {cause}");
                    return None;
                }
                Err(failed) => {
                    let delay = defer(deferred, delivery, Instant::now());
                    match failed {
                        AcceptFailed::Mail(MailError::Stopped)
                        | AcceptFailed::MoveUnconfirmed {
                            cause: MailError::Stopped,
                            ..
                        } => return Some(MailError::Stopped),
                        failed => {
                            if failed.move_uncertain() {
                                diagnose!(
                                    "hex-server: {delivery}: {failed}; if still in INBOX, \
                                     eligible again after {delay:?} or a restart"
                                );
                            } else {
                                diagnose!(
                                    "hex-server: {delivery} stays in INBOX, eligible again after \
                                     {delay:?} or a restart: {failed}"
                                );
                            }
                            if failed.ends_session() {
                                return None;
                            }
                        }
                    }
                }
            }
        }
        if let Err(e) = session.wait() {
            return Some(e);
        }
    }
}

/// Defers `delivery`, failed at `now`, and returns for how long.
fn defer(
    deferred: &mut HashMap<MailDelivery, Deferral>,
    delivery: MailDelivery,
    now: Instant,
) -> Duration {
    let delay = next_deferral(deferred.get(&delivery).map(|d| d.delay));
    deferred.insert(
        delivery,
        Deferral {
            until: now + delay,
            delay,
        },
    );
    delay
}

fn report(delivery: MailDelivery, recorded: Recorded) {
    match recorded {
        Recorded::Accepted {
            intake,
            repeat: true,
            ..
        } => {
            diagnose!("hex-server: {delivery} repeat delivery for Intake {intake}");
        }
        Recorded::Accepted {
            intake,
            run,
            category,
            repeat: false,
        } => {
            diagnose!(
                "hex-server: {delivery} accepted: Intake {intake} (run {run}), Category {category}"
            );
        }
        Recorded::Failed { run, refusal } => {
            diagnose!("hex-server: {delivery} refused, failed run {run}: {refusal}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(delays: impl Iterator<Item = Duration>) -> Vec<u64> {
        delays.map(|d| d.as_secs()).collect()
    }

    #[test]
    fn reconnects_wait_1_second_doubling_up_to_5_minutes() {
        let delays = std::iter::successors(Some(RECONNECT_FIRST), |d| Some(next_reconnect(*d)));
        assert_eq!(
            secs(delays.take(12)),
            [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300, 300]
        );
    }

    #[test]
    fn deferrals_wait_1_minute_doubling_up_to_an_hour() {
        let delays =
            std::iter::successors(Some(next_deferral(None)), |d| Some(next_deferral(Some(*d))));
        assert_eq!(
            secs(delays.take(9)),
            [60, 120, 240, 480, 960, 1920, 3600, 3600, 3600]
        );
    }

    #[test]
    fn a_delivery_failing_again_is_deferred_twice_as_long() {
        use hex_domain::{Uid, UidValidity};
        let delivery = MailDelivery {
            validity: UidValidity::new(7).unwrap(),
            uid: Uid::new(1).unwrap(),
        };
        let mut deferred = HashMap::new();
        let first = Instant::now();
        assert_eq!(defer(&mut deferred, delivery, first), DEFER_FIRST);
        assert_eq!(deferred[&delivery].until, first + DEFER_FIRST);
        let second = first + Duration::from_secs(90);
        assert_eq!(defer(&mut deferred, delivery, second), DEFER_FIRST * 2);
        assert_eq!(deferred[&delivery].until, second + DEFER_FIRST * 2);
    }
}
