//! Compile probes. Each feature switches one line of its probe from the compiling control to
//! the rejected variant; `tests/compile.rs` checks each rejection's error code and message.
//! Probes are only compiled, never run.

use std::sync::{Arc, Mutex};

use composition_spike_inner::application::{
    DateExtractor, Document, ExtractionFailed, FallbackLog, RecordFailed, ResolveFilingMonth,
};
use composition_spike_inner::domain::{DocumentDate, FilingMonth, UtcOffset};
use composition_spike_roots::adapters::{FixtureDates, RecordingLog, fallback_entry};
use composition_spike_roots::shaku_root::{DateExtractorComponent, FilingModule};
use shaku::{Component, HasComponent, Interface, Module, ModuleBuildContext, module};

/// A borrowed adapter as a component. Control: the same adapter over a leaked `'static` table.
pub fn borrowed_component() {
    let table: Vec<(&str, Option<DocumentDate>)> = vec![("invoice.txt", None)];
    #[cfg(feature = "borrowed_component")]
    let table = &table[..];
    #[cfg(not(feature = "borrowed_component"))]
    let table: &'static [_] = table.leak();
    let _ = FilingModule::builder()
        .with_component_override::<dyn DateExtractorComponent>(Box::new(FixtureDates(table)));
}

struct SinkLog<'a>(&'a Mutex<Vec<String>>);

impl FallbackLog for SinkLog<'_> {
    fn record(&mut self, document: &Document, month: FilingMonth) -> Result<(), RecordFailed> {
        self.0
            .lock()
            .map_err(|_| RecordFailed)?
            .push(fallback_entry(document, month));
        Ok(())
    }
}

/// A provider (the exclusive route) handing out a log that borrows the caller's sink. Control:
/// the same log over a leaked `'static` sink.
pub fn borrowed_provider() {
    let sink = Mutex::new(Vec::new());
    #[cfg(feature = "borrowed_provider")]
    let sink = &sink;
    #[cfg(not(feature = "borrowed_provider"))]
    let sink: &'static Mutex<Vec<String>> = Box::leak(Box::new(sink));
    let _ = FilingModule::builder()
        .with_provider_override::<dyn FallbackLog>(Box::new(move |_| Ok(Box::new(SinkLog(sink)))));
}

pub trait FallbackLogComponent: FallbackLog + Interface {}

impl<T: FallbackLog + Interface> FallbackLogComponent for T {}

pub struct MemoryLog(Vec<String>);

impl FallbackLog for MemoryLog {
    fn record(&mut self, document: &Document, month: FilingMonth) -> Result<(), RecordFailed> {
        self.0.push(fallback_entry(document, month));
        Ok(())
    }
}

impl<M: Module> Component<M> for MemoryLog {
    type Interface = dyn FallbackLogComponent;
    type Parameters = ();

    fn build(_: &mut ModuleBuildContext<M>, _: ()) -> Box<Self::Interface> {
        Box::new(Self(Vec::new()))
    }
}

module! {
    pub LogModule {
        components = [MemoryLog],
        providers = []
    }
}

/// A mutable service as a component, used through `resolve_ref`. Control: the only compiling
/// route to `&mut`, `Arc::get_mut`, which yields `None` while the module holds its `Arc`
/// (`tests/compile.rs` runs it).
pub fn mutable_component(module: &LogModule, document: &Document, month: FilingMonth) -> bool {
    #[cfg(feature = "mutable_component")]
    {
        let log: &dyn FallbackLogComponent = module.resolve_ref();
        log.record(document, month).is_ok()
    }
    #[cfg(not(feature = "mutable_component"))]
    {
        let mut log: Arc<dyn FallbackLogComponent> = module.resolve();
        Arc::get_mut(&mut log).is_some_and(|log| log.record(document, month).is_ok())
    }
}

#[cfg(feature = "single_thread_component")]
type Shared<T> = std::rc::Rc<T>;
#[cfg(not(feature = "single_thread_component"))]
type Shared<T> = Arc<T>;

/// An adapter holding a single-threaded `Rc`. Control: the same adapter holding an `Arc`.
pub struct LabelledDates {
    label: Shared<str>,
}

impl DateExtractor for LabelledDates {
    fn extract(&self, document: &Document) -> Result<Option<DocumentDate>, ExtractionFailed> {
        let text = str::from_utf8(&document.bytes).map_err(|_| ExtractionFailed)?;
        text.lines()
            .find_map(|line| line.strip_prefix(&*self.label))
            .map(|date| date.trim().parse().map_err(|_| ExtractionFailed))
            .transpose()
    }
}

impl<M: Module> Component<M> for LabelledDates {
    type Interface = dyn DateExtractorComponent;
    type Parameters = ();

    fn build(_: &mut ModuleBuildContext<M>, _: ()) -> Box<Self::Interface> {
        Box::new(Self {
            label: Shared::from("Date: "),
        })
    }
}

module! {
    pub LabelledDatesModule {
        components = [LabelledDates],
        providers = []
    }
}

/// Outside the container the same (in the feature build `Rc`-holding) adapter serves the use case in both builds.
pub fn single_thread_adapter_outside_the_container(document: &Document, offset: UtcOffset) {
    let dates = LabelledDates {
        label: Shared::from("Date: "),
    };
    let mut recorded = Vec::new();
    let _ = ResolveFilingMonth::new(&dates, Box::new(RecordingLog(&mut recorded)), offset)
        .resolve(document);
}

pub struct NoDates;

impl DateExtractor for NoDates {
    fn extract(&self, _: &Document) -> Result<Option<DocumentDate>, ExtractionFailed> {
        Ok(None)
    }
}

/// The Application port itself, with the thread-safety bounds added at the root, as a
/// component interface. Control: the root-side subtrait of `shaku::Interface`.
impl<M: Module> Component<M> for NoDates {
    #[cfg(feature = "framework_free_port_component")]
    type Interface = dyn DateExtractor + Send + Sync;
    #[cfg(not(feature = "framework_free_port_component"))]
    type Interface = dyn DateExtractorComponent;
    type Parameters = ();

    fn build(_: &mut ModuleBuildContext<M>, _: ()) -> Box<Self::Interface> {
        Box::new(Self)
    }
}
