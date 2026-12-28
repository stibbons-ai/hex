//! Runs extraction independently of the mailbox connection and the control socket.

use std::fmt::{self, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use hex_adapters::clock::SystemClock;
use hex_adapters::diagnose;
use hex_adapters::documents::SqliteDocumentStore;
use hex_adapters::imap::Stop;
use hex_adapters::mime::MimeEmail;
use hex_application::{
    ExtractDocuments, Extraction, IntakeStore, IntakeWork, LedgerError, Recorded,
};
use hex_domain::{AcceptanceFailed, DocumentId, IntakeAccepted, MailDelivery, MailSource};

const RETRY: Duration = Duration::from_secs(5 * 60);

pub(crate) fn run(state: &Path, intakes: &dyn IntakeWork, woken: Receiver<()>, stop: &Stop) {
    let reader = MimeEmail::default();
    let mut documents = None;
    while !stop.is_stopped() {
        if documents.is_none() {
            match SqliteDocumentStore::open(state) {
                Ok(store) => documents = Some(store),
                Err(error) => diagnose!(
                    "hex-server: cannot open Document store; extraction stays pending: {error}"
                ),
            }
        }
        if let Some(store) = &documents {
            let extract = ExtractDocuments::new(intakes, &reader, store, &SystemClock);
            match intakes.pending() {
                Ok(pending) => {
                    for id in pending {
                        if stop.is_stopped() {
                            return;
                        }
                        match extract.extract(id) {
                            Ok(None) => {}
                            Ok(Some(Extraction::Extracted(ids))) => diagnose!(
                                "hex-server: Intake {id} extracted {} Document(s): {}",
                                ids.len(),
                                DocumentIds(&ids)
                            ),
                            Ok(Some(Extraction::Failed { run, cause })) => {
                                diagnose!("hex-server: Intake {id} failed (run {run}): {cause}")
                            }
                            Err(error) => {
                                diagnose!("hex-server: Intake {id} stays pending: {error}")
                            }
                        }
                    }
                }
                Err(error) => diagnose!("hex-server: cannot scan pending Intakes: {error}"),
            }
        }
        if !stop.is_stopped() && woken.recv_timeout(RETRY) == Err(RecvTimeoutError::Disconnected) {
            return;
        }
    }
}

/// Writes IDs into the log without allocating a joined string for every Intake.
struct DocumentIds<'a>(&'a [DocumentId]);

impl fmt::Display for DocumentIds<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, id) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_char(' ')?;
            }
            write!(f, "{id}")?;
        }
        Ok(())
    }
}

/// Wakes extraction immediately after acceptance commits, even if MOVE is slow or fails.
pub(crate) struct WakeOnAcceptance<'a> {
    pub store: &'a dyn IntakeStore,
    pub wake: SyncSender<()>,
}

impl IntakeStore for WakeOnAcceptance<'_> {
    fn recorded(
        &self,
        source: &MailSource,
        delivery: MailDelivery,
    ) -> Result<Option<Recorded>, LedgerError> {
        self.store.recorded(source, delivery)
    }

    fn accept(
        &self,
        source: &MailSource,
        accepted: &IntakeAccepted,
        raw: &[u8],
    ) -> Result<Recorded, LedgerError> {
        let recorded = self.store.accept(source, accepted, raw)?;
        if matches!(recorded, Recorded::Accepted { .. }) {
            // An existing queued wake covers this Intake too; a disconnected worker must not block MOVE.
            let _ = self.wake.try_send(());
        }
        Ok(recorded)
    }

    fn refuse(
        &self,
        source: &MailSource,
        failed: &AcceptanceFailed,
    ) -> Result<Recorded, LedgerError> {
        self.store.refuse(source, failed)
    }
}
