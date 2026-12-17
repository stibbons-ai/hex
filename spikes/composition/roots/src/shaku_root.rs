//! Shaku 0.6.4 composition (default `thread_safe` feature). The container holds `'static`,
//! `Send + Sync` components behind `Arc` and creates `'static` provided services per call. The
//! use case is built outside it from what it resolves, borrowing the extractor.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use composition_spike_inner::application::{
    DateExtractor, Document, ExtractionFailed, FallbackLog, RecordFailed, ResolveFilingMonth,
};
use composition_spike_inner::domain::{DocumentDate, FilingMonth, UtcOffset};
use shaku::{
    Component, HasComponent, HasProvider, Interface, Module, ModuleBuildContext, Provider, module,
};

use crate::adapters::{FileFallbackLog, PrintedDateExtractor, fallback_entry};
use crate::report;
use crate::startup::{StartupError, load_utc_offset};

/// The awaited startup result, handed to the synchronous module build as component parameters.
pub trait FilingConfig: Interface {
    fn utc_offset(&self) -> UtcOffset;
    fn fallback_log(&self) -> &Path;
}

/// Neither field has a `#[shaku(default)]`, so a root that omits these parameters panics in
/// `build()` at runtime; explicit constructors make the omission a compile error.
#[derive(shaku::Component)]
#[shaku(interface = FilingConfig)]
pub struct LoadedConfig {
    utc_offset: UtcOffset,
    fallback_log: PathBuf,
}

impl FilingConfig for LoadedConfig {
    fn utc_offset(&self) -> UtcOffset {
        self.utc_offset
    }

    fn fallback_log(&self) -> &Path {
        &self.fallback_log
    }
}

/// Shaku resolves only trait objects of a named subtrait of `Interface` (`'static + Send +
/// Sync`); `dyn DateExtractor + Send + Sync` is rejected. This root-side subtrait keeps that
/// bound out of the Application port; the use case gets `&dyn DateExtractor` by upcasting.
pub trait DateExtractorComponent: DateExtractor + Interface {}

impl<T: DateExtractor + Interface> DateExtractorComponent for T {}

// Hand-written so the adapter itself stays free of Shaku attributes.
impl<M: Module> Component<M> for PrintedDateExtractor {
    type Interface = dyn DateExtractorComponent;
    type Parameters = ();

    fn build(_: &mut ModuleBuildContext<M>, _: ()) -> Box<Self::Interface> {
        Box::new(Self)
    }
}

/// The closest route to an exclusively owned service: a provider hands out a fresh `Box`
/// per call.
pub struct FileFallbackLogProvider;

impl<M: Module + HasComponent<dyn FilingConfig>> Provider<M> for FileFallbackLogProvider {
    type Interface = dyn FallbackLog;

    fn provide(module: &M) -> Result<Box<dyn FallbackLog>, Box<dyn Error>> {
        let config: &dyn FilingConfig = module.resolve_ref();
        Ok(Box::new(FileFallbackLog::new(
            config.fallback_log().to_owned(),
        )))
    }
}

module! {
    pub FilingModule {
        components = [LoadedConfig, PrintedDateExtractor],
        providers = [FileFallbackLogProvider]
    }
}

fn file(module: &FilingModule, document: &Document) -> String {
    let log: Box<dyn FallbackLog> = match module.provide() {
        Ok(log) => log,
        Err(_) => return format!("{} failed: fallback log unavailable", document.name),
    };
    let config: &dyn FilingConfig = module.resolve_ref();
    let dates: &dyn DateExtractorComponent = module.resolve_ref();
    let mut filing = ResolveFilingMonth::new(dates, log, config.utc_offset());
    report(document, &filing.resolve(document))
}

fn build(utc_offset: UtcOffset, fallback_log: PathBuf) -> shaku::ModuleBuilder<FilingModule> {
    FilingModule::builder().with_component_parameters::<LoadedConfig>(LoadedConfigParameters {
        utc_offset,
        fallback_log,
    })
}

/// Starts one Filing worker per Document and hands the running workers to the caller, which
/// joins them. The workers outlive this call and share the whole module through `Arc`. Each
/// worker asks the provider for its own log: the root chose `dyn FallbackLog` without `Send`
/// as the provided interface, so the log is created where it is used.
pub async fn production(
    settings: &Path,
    fallback_log: &Path,
    documents: Vec<Document>,
) -> Result<Vec<JoinHandle<String>>, StartupError> {
    let utc_offset = load_utc_offset(settings).await?;
    let module = Arc::new(build(utc_offset, fallback_log.to_owned()).build());
    Ok(documents
        .into_iter()
        .map(|document| {
            let module = Arc::clone(&module);
            thread::spawn(move || file(&module, &document))
        })
        .collect())
}

/// Workaround replacement: the container cannot hold a borrowed table, so it owns a copy.
pub struct OwnedFixtureDates(pub Vec<(String, Option<DocumentDate>)>);

impl DateExtractor for OwnedFixtureDates {
    fn extract(&self, document: &Document) -> Result<Option<DocumentDate>, ExtractionFailed> {
        self.0
            .iter()
            .find(|(name, _)| *name == document.name)
            .map(|(_, date)| *date)
            .ok_or(ExtractionFailed)
    }
}

/// Workaround replacement: a provider cannot hand out a borrow of the caller's vector, so the
/// caller and every provided log share it behind `Arc<Mutex<_>>`.
pub struct SharedRecordingLog(pub Arc<Mutex<Vec<String>>>);

impl FallbackLog for SharedRecordingLog {
    fn record(&mut self, document: &Document, month: FilingMonth) -> Result<(), RecordFailed> {
        self.0
            .lock()
            .map_err(|_| RecordFailed)?
            .push(fallback_entry(document, month));
        Ok(())
    }
}

/// Same use case on this thread with both replacements registered as overrides.
pub async fn with_replacements(
    settings: &Path,
    dates: Vec<(String, Option<DocumentDate>)>,
    recorded: Arc<Mutex<Vec<String>>>,
    documents: &[Document],
) -> Result<Vec<String>, StartupError> {
    let utc_offset = load_utc_offset(settings).await?;
    let module = build(utc_offset, PathBuf::new())
        .with_component_override::<dyn DateExtractorComponent>(Box::new(OwnedFixtureDates(dates)))
        .with_provider_override::<dyn FallbackLog>(Box::new(move |_| {
            Ok(Box::new(SharedRecordingLog(Arc::clone(&recorded))))
        }))
        .build();
    Ok(documents
        .iter()
        .map(|document| file(&module, document))
        .collect())
}
