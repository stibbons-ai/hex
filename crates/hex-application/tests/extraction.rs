use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use hex_application::{
    CandidatePart, Clock, Document, DocumentStore, DocumentStoreError, ExtractDocuments,
    Extraction, IntakeWork, LedgerError, ReadEmail, StoredDocument, UnreadableEmail,
};
use hex_domain::{
    DocumentId, DocumentType, IntakeFailure, IntakeId, IntakeState, OccurredAt, PartPosition, RunId,
};

struct Intake {
    state: Cell<IntakeState>,
    run: RunId,
}

impl IntakeWork for Intake {
    fn pending(&self) -> Result<Vec<IntakeId>, LedgerError> {
        unreachable!()
    }

    fn load_pending(&self, _: IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError> {
        Ok((self.state.get() == IntakeState::Pending).then(|| (self.run, b"accepted".to_vec())))
    }

    fn record_extracted(&self, _: IntakeId, run: RunId) -> Result<(), LedgerError> {
        assert_eq!(run, self.run);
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

    fn get(&self, id: DocumentId) -> Result<Option<StoredDocument>, LedgerError> {
        Ok(self.documents.borrow().get(&id).cloned())
    }
}

struct Time;
impl Clock for Time {
    fn now(&self) -> OccurredAt {
        OccurredAt::from_unix_millis(1)
    }
}

#[test]
fn writing_only_some_documents_leaves_the_intake_pending_and_replay_finishes_it() {
    let id = IntakeId::generate();
    let intake = Intake {
        state: Cell::new(IntakeState::Pending),
        run: RunId::generate(),
    };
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

    store.fail.set(None);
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
    assert_eq!(replay.extract(id).unwrap(), None);
}

#[test]
fn unreadable_and_empty_intakes_record_distinct_failures_once_under_the_current_run() {
    for (parts, cause) in [
        (Err(UnreadableEmail), IntakeFailure::UnreadableEmail),
        (Ok(&[][..]), IntakeFailure::NoDocuments),
    ] {
        let id = IntakeId::generate();
        let intake = Intake {
            state: Cell::new(IntakeState::Pending),
            run: RunId::generate(),
        };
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
