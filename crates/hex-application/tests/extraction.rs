use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::error::Error;
use std::time::Duration;

use hex_application::{
    CandidatePart, Clock, Document, DocumentExpired, DocumentReadError, DocumentStore,
    DocumentStoreError, ExtractDocuments, ExtractError, Extraction, IntakeWork, LedgerError,
    ReadEmail, StoredDocument, UnreadableEmail,
};
use hex_domain::{
    DocumentId, DocumentReceived, DocumentType, IntakeFailure, IntakeId, IntakeState, OccurredAt,
    PartPosition, RunId,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IntakeFault {
    Load,
    Extracted,
    Failed,
}

struct Intake {
    state: Cell<IntakeState>,
    run: RunId,
    fault: Cell<Option<IntakeFault>>,
    blocked_handoff: Cell<Option<DocumentId>>,
    handoffs: RefCell<Vec<DocumentReceived>>,
}

impl Intake {
    fn new() -> Self {
        Self {
            state: Cell::new(IntakeState::Pending),
            run: RunId::generate(),
            fault: Cell::new(None),
            blocked_handoff: Cell::new(None),
            handoffs: RefCell::default(),
        }
    }

    fn check(&self, fault: IntakeFault) -> Result<(), LedgerError> {
        if self.fault.get() == Some(fault) {
            return Err(LedgerError::InUse);
        }
        Ok(())
    }
}

impl IntakeWork for Intake {
    fn last_pending(&self) -> Result<i64, LedgerError> {
        unreachable!()
    }

    fn next_pending(
        &self,
        _: i64,
    ) -> Result<Option<hex_application::PendingIntakeRow>, LedgerError> {
        unreachable!()
    }

    fn load_pending(&self, _: IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError> {
        self.check(IntakeFault::Load)?;
        Ok((self.state.get() == IntakeState::Pending).then(|| (self.run, b"accepted".to_vec())))
    }

    fn hand_off(&self, received: &DocumentReceived) -> Result<(), LedgerError> {
        assert_eq!(self.state.get(), IntakeState::Pending);
        if self.blocked_handoff.get() == Some(received.document) {
            return Err(LedgerError::InUse);
        }
        let mut handoffs = self.handoffs.borrow_mut();
        if !handoffs.iter().any(|e| e.document == received.document) {
            handoffs.push(*received);
        }
        Ok(())
    }

    fn record_extracted(&self, _: IntakeId, run: RunId) -> Result<(), LedgerError> {
        assert_eq!(run, self.run);
        self.check(IntakeFault::Extracted)?;
        self.state.set(IntakeState::Extracted);
        Ok(())
    }

    fn record_failed(
        &self,
        _: IntakeId,
        run: RunId,
        cause: IntakeFailure,
    ) -> Result<(), LedgerError> {
        assert_eq!(run, self.run);
        self.check(IntakeFault::Failed)?;
        self.state.set(IntakeState::Failed(cause));
        Ok(())
    }
}

struct Reader(Result<&'static [(u32, &'static [u8])], UnreadableEmail>);

impl ReadEmail for Reader {
    fn parts<'a>(&self, raw: &'a [u8]) -> Result<Vec<CandidatePart<'a>>, UnreadableEmail> {
        assert_eq!(raw, b"accepted");
        Ok(self
            .0?
            .iter()
            .map(|&(position, bytes)| CandidatePart {
                position: PartPosition::new(position),
                declared_type: "application/pdf".into(),
                name: None,
                referenced_by_cid: false,
                bytes: bytes.into(),
            })
            .collect())
    }
}

#[derive(Default)]
struct Store {
    documents: RefCell<HashMap<DocumentId, StoredDocument>>,
    fail: Cell<Option<DocumentId>>,
    cutoff: Cell<Option<OccurredAt>>,
}

impl DocumentStore for Store {
    fn put(
        &self,
        id: DocumentId,
        document: &Document<'_>,
        at: OccurredAt,
    ) -> Result<(), DocumentStoreError> {
        if self.fail.get() == Some(id) {
            return Err(LedgerError::InUse.into());
        }
        let copy = StoredDocument {
            document: Document {
                kind: document.kind,
                name: None,
                bytes: document.bytes.to_vec().into(),
            },
            stored_at: at,
        };
        let mut documents = self.documents.borrow_mut();
        let stored = documents.entry(id).or_insert(copy);
        assert!(
            &stored.document == document,
            "replay must write identical metadata and bytes"
        );
        Ok(())
    }

    fn get(&self, id: DocumentId) -> Result<Option<StoredDocument>, DocumentReadError> {
        Ok(self.documents.borrow().get(&id).cloned())
    }

    fn purge_through(&self, cutoff: OccurredAt) -> Result<usize, LedgerError> {
        self.cutoff.set(Some(cutoff));
        Ok(2)
    }
}

struct Time;
impl Clock for Time {
    fn now(&self) -> OccurredAt {
        OccurredAt::from_unix_millis(1)
    }
}

#[test]
fn document_read_errors_expose_expiry_guidance_and_typed_sources() {
    let expired = DocumentExpired {
        document: DocumentId::derive(IntakeId::derive(b"expired document"), PartPosition::new(0)),
        stored_at: OccurredAt::from_unix_millis(42),
    };
    let error = DocumentReadError::Expired(expired);
    assert_eq!(
        error.to_string(),
        format!(
            "Document {} expired and must be supplied again",
            expired.document
        )
    );
    assert_eq!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<DocumentExpired>()),
        Some(&expired)
    );

    let error = DocumentReadError::Storage(LedgerError::InUse);
    assert!(matches!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<LedgerError>()),
        Some(LedgerError::InUse)
    ));
}

#[test]
fn expiry_subtracts_retention_without_expiring_epoch_documents_early() {
    struct At(u64);
    impl Clock for At {
        fn now(&self) -> OccurredAt {
            OccurredAt::from_unix_millis(self.0)
        }
    }

    let store = Store::default();
    let retention = Duration::from_millis(100);
    for (now, count, cutoff) in [(99, 0, None), (100, 2, Some(0)), (123, 2, Some(23))] {
        let clock = At(now);
        let expiry = hex_application::ExpireDocuments::new(&store, &clock, retention);
        assert_eq!(
            expiry.expire().unwrap(),
            (OccurredAt::from_unix_millis(now), count)
        );
        assert_eq!(
            store.cutoff.take(),
            cutoff.map(OccurredAt::from_unix_millis)
        );
    }
}

#[test]
fn writing_only_some_documents_leaves_the_intake_pending_and_replay_finishes_it() {
    let id = IntakeId::derive(b"\r\nextraction fixture");
    let intake = Intake::new();
    let store = Store::default();
    let reader = Reader(Ok(&[(2, b"first"), (4, b"second")]));
    let first = DocumentId::derive(id, PartPosition::new(2));
    let second = DocumentId::derive(id, PartPosition::new(4));
    store.fail.set(Some(second));
    let extract = ExtractDocuments::new(&intake, &reader, &store, &Time);
    assert!(extract.extract(id).is_err());
    assert_eq!(intake.state.get(), IntakeState::Pending);
    assert_eq!(
        store.get(first).unwrap().unwrap().document.bytes.as_ref(),
        b"first"
    );
    assert!(store.get(second).unwrap().is_none());
    let [event] = intake.handoffs.borrow()[..] else {
        panic!("only the stored Document should be handed off");
    };
    assert_eq!((event.document, event.intake), (first, id));
    assert_eq!(event.at, store.get(first).unwrap().unwrap().stored_at);

    store.fail.set(None);
    intake.blocked_handoff.set(Some(second));
    assert!(matches!(
        extract.extract(id),
        Err(ExtractError::Intake(LedgerError::InUse))
    ));
    assert_eq!(intake.state.get(), IntakeState::Pending);
    assert_eq!(intake.handoffs.borrow().as_slice(), [event]);
    assert_eq!(
        store.get(second).unwrap().unwrap().document.bytes.as_ref(),
        b"second"
    );
    intake.blocked_handoff.set(None);
    let replay = ExtractDocuments::new(&intake, &reader, &store, &Time);
    assert_eq!(
        replay.extract(id).unwrap(),
        Some(Extraction::Extracted(vec![first, second]))
    );
    assert_eq!(intake.state.get(), IntakeState::Extracted);
    assert_eq!(
        store.get(first).unwrap().unwrap().document.bytes.as_ref(),
        b"first"
    );
    let last = store.get(second).unwrap().unwrap();
    assert_eq!(last.document.kind, DocumentType::Pdf);
    assert_eq!(last.document.bytes.as_ref(), b"second");
    let [earlier, later] = intake.handoffs.borrow()[..] else {
        panic!("both Documents should be handed off");
    };
    assert_eq!(earlier, event);
    assert_eq!(
        (later.document, later.intake, later.at),
        (second, id, last.stored_at)
    );
    assert_eq!(replay.extract(id).unwrap(), None);
}

#[test]
fn intake_errors_leave_the_original_work_pending_for_replay() {
    for fault in [
        IntakeFault::Load,
        IntakeFault::Extracted,
        IntakeFault::Failed,
    ] {
        let id = IntakeId::derive(b"\r\nextraction fixture");
        let intake = Intake::new();
        intake.fault.set(Some(fault));
        let store = Store::default();
        let reader = Reader(if fault == IntakeFault::Failed {
            Err(UnreadableEmail)
        } else {
            Ok(&[(2, b"document")])
        });
        let document = DocumentId::derive(id, PartPosition::new(2));
        let assert_bytes = || {
            assert_eq!(
                store
                    .get(document)
                    .unwrap()
                    .unwrap()
                    .document
                    .bytes
                    .as_ref(),
                b"document"
            );
        };

        let extract = ExtractDocuments::new(&intake, &reader, &store, &Time);
        assert!(
            matches!(
                extract.extract(id),
                Err(ExtractError::Intake(LedgerError::InUse))
            ),
            "{fault:?}"
        );
        assert_eq!(intake.state.get(), IntakeState::Pending);
        if fault == IntakeFault::Extracted {
            assert_bytes();
        } else {
            assert!(store.documents.borrow().is_empty());
        }

        intake.fault.set(None);
        let outcome = extract.extract(id).unwrap();
        if fault == IntakeFault::Failed {
            assert_eq!(
                outcome,
                Some(Extraction::Failed {
                    run: intake.run,
                    cause: IntakeFailure::UnreadableEmail,
                })
            );
            assert_eq!(
                intake.state.get(),
                IntakeState::Failed(IntakeFailure::UnreadableEmail)
            );
            assert!(store.documents.borrow().is_empty());
        } else {
            assert_eq!(outcome, Some(Extraction::Extracted(vec![document])));
            assert_eq!(intake.state.get(), IntakeState::Extracted);
            assert_bytes();
        }
        assert_eq!(extract.extract(id).unwrap(), None);
    }
}

#[test]
fn unreadable_and_empty_intakes_record_distinct_failures_once_under_the_current_run() {
    for (parts, cause) in [
        (Err(UnreadableEmail), IntakeFailure::UnreadableEmail),
        (Ok(&[][..]), IntakeFailure::NoDocuments),
    ] {
        let id = IntakeId::derive(b"\r\nextraction fixture");
        let intake = Intake::new();
        let store = Store::default();
        let reader = Reader(parts);
        let extract = ExtractDocuments::new(&intake, &reader, &store, &Time);
        assert_eq!(
            extract.extract(id).unwrap(),
            Some(Extraction::Failed {
                run: intake.run,
                cause
            })
        );
        assert_eq!(intake.state.get(), IntakeState::Failed(cause));
        assert!(store.documents.borrow().is_empty());
        assert_eq!(extract.extract(id).unwrap(), None);
    }
}
