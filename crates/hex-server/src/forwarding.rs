//! One worker per enabled target. No network call holds a state-store lock.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use hex_adapters::clock::SystemClock;
use hex_adapters::diagnose;
use hex_adapters::mail_transport::Stop;
use hex_application::Clock;
use hex_application::forwarding::{
    ForwardDocument, ForwardingOutcome, ForwardingStore, SendDocument,
};
use hex_domain::{ForwardingFailure, ForwardingTarget, OccurredAt};

use crate::extraction::Documents;

const MAX_WAIT: Duration = Duration::from_secs(60);

pub(crate) fn run(
    documents: &Documents<'_>,
    store: &dyn ForwardingStore,
    sender: &dyn SendDocument,
    target: ForwardingTarget,
    wake: Receiver<()>,
    stop: &Stop,
) {
    while !stop.is_stopped() {
        let mut next = None;
        let mut store_error = false;
        if let Some(documents) = documents.store.get() {
            let forward = ForwardDocument {
                store,
                documents,
                sender,
                clock: &SystemClock,
                target,
            };
            match store.pending_forwarding(target) {
                Err(error) => {
                    diagnose!(
                        "hex-server: Forwarding {target}: cannot scan pending Documents: {error}"
                    );
                    store_error = true;
                }
                Ok(pending) => {
                    for row in pending {
                        if stop.is_stopped() {
                            return;
                        }
                        let item = match row {
                            Ok(item) => item,
                            Err(error) => {
                                diagnose!(
                                    "hex-server: Forwarding {target}: cannot read pending Document: {error}"
                                );
                                continue;
                            }
                        };
                        if item.due > SystemClock.now() {
                            earlier(&mut next, item.due);
                            continue;
                        }
                        let id = item.document;
                        let unauthorized = match forward.forward(item) {
                            Ok((run, ForwardingOutcome::Succeeded)) => {
                                diagnose!(
                                    "hex-server: forwarded {id} to {target} (run {run}): SMTP handoff confirmed"
                                );
                                false
                            }
                            Ok((run, ForwardingOutcome::Retry { due, error })) => {
                                diagnose!(
                                    "hex-server: Forwarding {id} to {target} (run {run}) will retry at Unix ms {}: {error}",
                                    due.unix_millis()
                                );
                                earlier(&mut next, due);
                                false
                            }
                            Ok((run, ForwardingOutcome::Failed { failure, error })) => {
                                if let Some(error) = error {
                                    diagnose!(
                                        "hex-server: Forwarding {id} to {target} (run {run}) failed: {failure}; {error}"
                                    );
                                } else {
                                    diagnose!(
                                        "hex-server: Forwarding {id} to {target} (run {run}) failed: {failure}"
                                    );
                                }
                                failure == ForwardingFailure::Unauthorized
                            }
                            Err(error) => {
                                diagnose!(
                                    "hex-server: Forwarding {id} to {target} (run {}) stays pending: {}",
                                    error.run,
                                    error.error
                                );
                                store_error = true;
                                error.stop_target
                            }
                        };
                        if unauthorized {
                            diagnose!(
                                "hex-server: Forwarding {target} stopped until restart: credentials refused"
                            );
                            return;
                        }
                    }
                }
            }
        }
        if store_error {
            if !stop.sleep(MAX_WAIT) {
                return;
            }
        } else {
            let wait = next.map_or(MAX_WAIT, |due| {
                Duration::from_millis(
                    due.unix_millis()
                        .saturating_sub(SystemClock.now().unix_millis()),
                )
                .min(MAX_WAIT)
            });
            if !stop.is_stopped() && wake.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected)
            {
                return;
            }
        }
    }
}

fn earlier(next: &mut Option<OccurredAt>, due: OccurredAt) {
    *next = Some(next.map_or(due, |other| other.min(due)));
}
