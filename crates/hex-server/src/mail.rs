//! The mail worker: scans INBOX on connecting, then waits with IDLE (or polls) and rescans,
//! accepting each delivery in turn. A delivery that fails is deferred, with a growing delay,
//! behind every other delivery, so a stalled or failing one cannot starve the rest. Lost
//! connections are retried with a growing delay as well. [`Stop`] ends it promptly.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use hex_adapters::diagnose;
use hex_adapters::imap::{ImapMailbox, Stop};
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
        reconnect = (reconnect * 2).min(RECONNECT_MAX);
    }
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
                Err(AcceptFailed::Unmoved {
                    recorded,
                    cause: cause @ MailError::TooLarge { .. },
                }) => {
                    report(delivery, recorded);
                    diagnose!("hex-server: {delivery} is moved after reconnecting: {cause}");
                    return None;
                }
                Err(failed) => {
                    let delay = deferred
                        .get(&delivery)
                        .map_or(DEFER_FIRST, |d| (d.delay * 2).min(DEFER_MAX));
                    deferred.insert(
                        delivery,
                        Deferral {
                            until: Instant::now() + delay,
                            delay,
                        },
                    );
                    match failed {
                        AcceptFailed::Mail(MailError::Stopped)
                        | AcceptFailed::Unmoved {
                            cause: MailError::Stopped,
                            ..
                        } => return Some(MailError::Stopped),
                        failed => {
                            diagnose!(
                                "hex-server: {delivery} stays in INBOX, retried in {delay:?} \
                                 or after a restart: {failed}"
                            );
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

fn report(delivery: MailDelivery, recorded: Recorded) {
    match recorded {
        Recorded::Accepted {
            intake,
            run,
            category,
        } => {
            diagnose!(
                "hex-server: {delivery} accepted: Intake {intake} pending (run {run}), \
                 Category {category}"
            );
        }
        Recorded::Failed { run, refusal } => {
            diagnose!("hex-server: {delivery} refused, failed run {run}: {refusal}");
        }
    }
}
