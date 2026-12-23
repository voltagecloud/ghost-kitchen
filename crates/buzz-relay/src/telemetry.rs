//! OpenTelemetry tracing initialisation.
//!
//! ```text
//! ┌────────────────────────────────────────────────────────────────────┐
//! │  tracing crate (spans + events from #[instrument] and macros)      │
//! │          │                                                          │
//! │          ├── fmt::layer().json() → stdout  (always on)             │
//! │          ├── CompactTreeLayer (only when BUZZ_TRACE_FILE is set)   │
//! │          └── OpenTelemetryLayer (only when endpoint env var set)   │
//! │                    ↓                                               │
//! │              SdkTracerProvider + OTLP batch exporter               │
//! │                    ↓                                               │
//! │              OTLP gRPC → collector / Datadog Agent                 │
//! └────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! When `OTEL_EXPORTER_OTLP_ENDPOINT` is **unset** this module is a no-op:
//! the JSON stdout logs continue to work exactly as before and no OTLP
//! connection is attempted.
//!
//! Standard OTEL env vars honoured:
//! - `OTEL_SERVICE_NAME` (default: `buzz-relay`; read explicitly — not via SDK detector)
//! - `OTEL_RESOURCE_ATTRIBUTES` (overlaid by [`EnvResourceDetector`])
//! - `OTEL_TRACES_SAMPLER` (default: `parentbased_always_on`)
//! - `OTEL_TRACES_SAMPLER_ARG`

use std::{
    fmt,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use opentelemetry::trace::{SpanId, TraceContextExt as _, TraceId};
use opentelemetry_otlp::ExporterBuildError;
use opentelemetry_sdk::{resource::EnvResourceDetector, trace::SdkTracerProvider, Resource};
use spanshot::{CompactTreeLayer, TraceConfig};
use tokio::sync::oneshot;
use tracing::{Event, Subscriber};
use tracing_subscriber::{
    filter::Targets,
    fmt::{
        format::{Format, FormatEvent, FormatFields, Json, Writer},
        FmtContext, MakeWriter,
    },
    layer::{Filter, SubscriberExt as _},
    registry::LookupSpan,
    EnvFilter, Layer,
};

/// Captures the subscriber dispatch used to resolve tracing span IDs to their
/// OpenTelemetry contexts.
#[derive(Clone, Default)]
pub struct TraceContextLookup {
    dispatch: Arc<OnceLock<tracing::dispatcher::WeakDispatch>>,
}

impl TraceContextLookup {
    /// Build a JSON formatter backed by this subscriber dispatch lookup.
    pub fn json_formatter(&self, enabled: bool) -> TraceContextJson {
        TraceContextJson {
            inner: tracing_subscriber::fmt::format()
                .json()
                .flatten_event(true)
                // `spans` already ends with the current span.
                .with_current_span(false),
            enabled,
            context_lookup: self.clone(),
        }
    }

    fn nearest_otel_context(&self, span_id: &tracing::span::Id) -> Option<opentelemetry::Context> {
        let dispatch = self.dispatch.get()?.upgrade()?;
        let registry = dispatch.downcast_ref::<tracing_subscriber::Registry>()?;

        let context = registry.span(span_id)?.scope().find_map(|span| {
            let context = tracing_opentelemetry::get_otel_context(&span.id(), &dispatch)?;
            context.span().span_context().is_valid().then_some(context)
        });
        context
    }
}

impl<S: Subscriber> Layer<S> for TraceContextLookup {
    fn on_register_dispatch(&self, subscriber: &tracing::Dispatch) {
        let _ = self.dispatch.set(subscriber.downgrade());
    }
}

/// JSON event formatter that adds the active OpenTelemetry trace context.
///
/// Datadog recognizes the OpenTelemetry-standard `trace_id` and `span_id`
/// fields when they are lowercase hexadecimal strings. Events outside a valid
/// OpenTelemetry span retain the standard `tracing-subscriber` JSON format.
pub struct TraceContextJson {
    inner: Format<Json>,
    enabled: bool,
    context_lookup: TraceContextLookup,
}

struct CorrelationWriter<'writer> {
    inner: Writer<'writer>,
    trace_id: TraceId,
    span_id: SpanId,
    injected: bool,
}

impl fmt::Write for CorrelationWriter<'_> {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if self.injected {
            return self.inner.write_str(value);
        }

        let Some(object_start) = value.find('{') else {
            return self.inner.write_str(value);
        };
        self.inner.write_str(&value[..=object_start])?;
        write!(
            self.inner,
            "\"trace_id\":\"{}\",\"span_id\":\"{}\",",
            self.trace_id, self.span_id
        )?;
        self.injected = true;
        self.inner.write_str(&value[object_start + 1..])
    }
}

impl<S, N> FormatEvent<S, N> for TraceContextJson
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    N: for<'writer> FormatFields<'writer> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        if !self.enabled {
            return self.inner.format_event(ctx, writer, event);
        }

        let otel_context = match event.parent() {
            Some(span_id) => self.context_lookup.nearest_otel_context(span_id),
            None if event.is_contextual() => Some(opentelemetry::Context::current()),
            None => None,
        };
        let Some(otel_context) = otel_context else {
            return self.inner.format_event(ctx, writer, event);
        };
        let otel_span = otel_context.span();
        let span_context = otel_span.span_context();

        if !span_context.is_valid() {
            return self.inner.format_event(ctx, writer, event);
        }

        let trace_id = span_context.trace_id();
        let span_id = span_context.span_id();

        // Events may define fields with the correlation names themselves. In
        // that uncommon case, overwrite them rather than emitting duplicate
        // JSON keys. Preserve the allocation-free streaming path for ordinary
        // events.
        let fields = event.metadata().fields();
        if fields.field("trace_id").is_some() || fields.field("span_id").is_some() {
            let mut json = String::new();
            self.inner
                .format_event(ctx, Writer::new(&mut json), event)?;
            let mut object: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(json.trim_end()).map_err(|_| fmt::Error)?;
            object.insert("trace_id".into(), trace_id.to_string().into());
            object.insert("span_id".into(), span_id.to_string().into());
            writer.write_str(&serde_json::to_string(&object).map_err(|_| fmt::Error)?)?;
            return writeln!(writer);
        }

        let mut writer = CorrelationWriter {
            inner: writer,
            trace_id,
            span_id,
            injected: false,
        };
        self.inner
            .format_event(ctx, Writer::new(&mut writer), event)
    }
}

/// Build the relay's tracing subscriber.
///
/// Each output keeps its own filter, so `rust_log`, `otel_directives` and the
/// compact span-tree recorder never narrow one another.
pub fn relay_subscriber<W>(
    tracer_provider: Option<&SdkTracerProvider>,
    rust_log: Option<&str>,
    otel_directives: Option<&str>,
    compact_tree: Option<CompactTreeLayer>,
    log_writer: W,
) -> impl Subscriber + Send + Sync
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    use opentelemetry::trace::TracerProvider as _;

    let lookup = TraceContextLookup::default();
    let lookup_layer = tracer_provider.map(|_| {
        lookup
            .clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::OFF)
    });
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .event_format(lookup.json_formatter(tracer_provider.is_some()))
                .with_writer(log_writer)
                .with_filter(log_filter(rust_log)),
        )
        .with(tracer_provider.map(|provider| {
            tracing_opentelemetry::layer()
                .with_tracer(provider.tracer("buzz-relay"))
                .with_filter(otel_filter(otel_directives))
        }))
        .with(lookup_layer)
        .with(compact_tree.map(|layer| layer.with_filter(compact_tree_filter())))
}

/// The stdout log filter: `RUST_LOG`, or the relay's own `info` events.
pub fn log_filter<S>(rust_log: Option<&str>) -> DirectiveFilter<S> {
    directive_filter(rust_log.unwrap_or("buzz_relay=info"))
}

/// Build the filter for spans exported through OpenTelemetry.
///
/// This is intentionally independent from `RUST_LOG`: changing stdout log
/// verbosity must not remove parent spans from exported traces. Set
/// `BUZZ_OTEL_FILTER` to override the default targets. Access lines
/// (`buzz_relay::access`) are off by default: they already reach stdout, and
/// exporting them again as span events would duplicate every pubkey.
pub fn otel_filter<S>(configured: Option<&str>) -> DirectiveFilter<S> {
    directive_filter(
        configured.unwrap_or("buzz_relay=info,buzz_relay::access=off,buzz_datastore=info"),
    )
}

/// A per-layer filter built from `RUST_LOG`-style directives.
pub type DirectiveFilter<S> = Box<dyn Filter<S> + Send + Sync>;

/// Builds a per-layer filter from `RUST_LOG`-style directives.
///
/// A plain list of `target=level` directives filters through [`Targets`],
/// which keeps no per-span state. [`EnvFilter`] takes a shared lock on every
/// span enter and exit even when no directive names a span, and every poll
/// of an instrumented future enters its span, so under a connection burst
/// that lock is contended on every worker. Directives naming spans or fields
/// keep `EnvFilter`, which alone understands them.
pub fn directive_filter<S>(directives: &str) -> DirectiveFilter<S> {
    match plain_targets(directives) {
        Some(targets) => Box::new(targets),
        None => Box::new(EnvFilter::new(directives)),
    }
}

/// `directives` as [`Targets`] when each one is a bare level, a bare target
/// or `target=level`. `Targets` would read a span directive such as
/// `[conn]=debug` as a target name, so anything else is not plain.
fn plain_targets(directives: &str) -> Option<Targets> {
    let plain = directives.split(',').all(|directive| {
        // `Targets` reads `=debug` as an empty target prefix that matches
        // everything; `EnvFilter` rejects it. `EnvFilter` reads an empty
        // level (`buzz_relay=`) as TRACE; `Targets` reads it as ERROR.
        !directive.is_empty()
            && !directive.starts_with('=')
            && !directive.ends_with('=')
            && directive
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-' | '='))
    });
    plain.then(|| directives.parse().ok()).flatten()
}

/// Build the OTEL [`Resource`] used by the trace provider.
///
/// Strategy (priority order):
/// 1. `service.name` in `OTEL_RESOURCE_ATTRIBUTES` — overlaid last by
///    [`EnvResourceDetector`], wins over everything below.
/// 2. `OTEL_SERVICE_NAME` — read explicitly (non-empty wins over the fallback).
/// 3. Hard-coded fallback `buzz-relay`.
///
/// Note: [`EnvResourceDetector`] only reads `OTEL_RESOURCE_ATTRIBUTES`; it
/// does **not** read `OTEL_SERVICE_NAME`.  `SdkProvidedResourceDetector` does
/// read `OTEL_SERVICE_NAME` but always emits a `service.name` key (falling
/// back to `unknown_service:<exe>` when unset), which would clobber our
/// `buzz-relay` default.  We therefore read `OTEL_SERVICE_NAME` explicitly
/// so the fallback is fully under our control.
///
/// The tracer provider receives this `Resource` so Datadog can identify
/// spans under the correct `service.name`.
pub fn service_resource() -> Resource {
    // Honor OTEL_SERVICE_NAME when set+non-empty; otherwise use buzz-relay.
    // EnvResourceDetector overlays OTEL_RESOURCE_ATTRIBUTES last, so an
    // explicit service.name there still wins over OTEL_SERVICE_NAME per spec.
    let service_name = std::env::var("OTEL_SERVICE_NAME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "buzz-relay".to_string());

    Resource::builder_empty()
        .with_service_name(service_name)
        .with_detector(Box::new(EnvResourceDetector::new()))
        .build()
}

/// Outcome of [`try_init_tracer`], distinguishing the two disabled states so
/// the caller can log appropriately after the tracing subscriber is installed.
pub enum TracerInit {
    /// OTLP endpoint configured; provider is live and ready.
    Enabled(SdkTracerProvider),
    /// `OTEL_EXPORTER_OTLP_ENDPOINT` was unset — no-op, no connection.
    Disabled,
    /// Endpoint was set but the exporter failed to build. The inner error is
    /// diagnostic data only and must not be logged: exporter errors can
    /// include credential-bearing endpoint URLs.
    ExporterBuildFailed(String),
}

/// Build and install the OTEL tracer provider, returning the outcome so the
/// caller can act after the tracing subscriber is ready.
///
/// Deliberately does **not** call `tracing::warn!` internally — the subscriber
/// may not be installed yet at call time, which would silently drop the event.
/// Callers may log a fixed, credential-free message for
/// [`TracerInit::ExporterBuildFailed`], but must not log its inner error.
pub fn try_init_tracer(resource: Resource) -> TracerInit {
    if std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_err() {
        return TracerInit::Disabled;
    }

    let result = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .build();
    classify_exporter_result(result, resource)
}

/// Environment-variable prefix for the opt-in compact span-tree recorder.
///
/// `BUZZ_TRACE_FILE` turns it on; `BUZZ_TRACE_SLOW_MS` and
/// `BUZZ_TRACE_PLAIN_FIELDS` tune it. See [`CompactTreeInit`].
pub const COMPACT_TREE_ENV_PREFIX: &str = "BUZZ_TRACE";

/// Capture spans independently of the log and export filters. Only warnings
/// and errors contribute event marks to the recording.
fn compact_tree_filter<S>() -> impl Filter<S> {
    tracing_subscriber::filter::filter_fn(|meta| {
        meta.is_span() || *meta.level() <= tracing::Level::WARN
    })
}

/// Size at which the recorder stops, counting what the file already held.
///
/// Folding bounds one tree, not the number of requests, so a recording left
/// on would otherwise fill the relay's volume.
const COMPACT_TREE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Why the compact span-tree recorder did not start, or stopped early.
///
/// Carries a bounded reason rather than the underlying error: a trace path
/// comes from the environment, and its error text is not worth widening the
/// startup log surface for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactTreeFailure {
    /// A `BUZZ_TRACE_*` value did not parse.
    Setting,
    /// The trace file could not be opened for appending.
    Open,
    /// The next trace would take the file past [`COMPACT_TREE_MAX_BYTES`].
    Full,
    /// Writing a trace failed, for example because the volume is full.
    Write,
}

impl CompactTreeFailure {
    /// A fixed message safe to log.
    pub fn message(self) -> &'static str {
        match self {
            Self::Setting => "Invalid BUZZ_TRACE_* setting; compact span-tree recording disabled",
            Self::Open => "Could not open BUZZ_TRACE_FILE; compact span-tree recording disabled",
            Self::Full => {
                "BUZZ_TRACE_FILE reached its size limit; compact span-tree recording stopped and the capture is incomplete"
            }
            Self::Write => {
                "Could not write BUZZ_TRACE_FILE; compact span-tree recording stopped and the capture is incomplete"
            }
        }
    }
}

/// A trace file that can drop a partly written record.
trait TraceSink: Write {
    fn truncate(&mut self, len: u64) -> io::Result<()>;
}

impl TraceSink for File {
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }
}

/// Appends whole records up to a size limit, then stops for good.
///
/// [`CompactTreeLayer`] passes each record, newline included, to one `write`
/// call and discards the result. This writer therefore reports the first
/// failure through `stopped`, so the relay can log it outside the subscriber
/// callback.
struct BoundedTraceWriter<W> {
    sink: W,
    len: u64,
    max_bytes: u64,
    /// Taken when recording stops; `None` rejects every later record.
    stopped: Option<oneshot::Sender<CompactTreeFailure>>,
}

impl<W: TraceSink> BoundedTraceWriter<W> {
    fn new(sink: W, len: u64, max_bytes: u64) -> (Self, oneshot::Receiver<CompactTreeFailure>) {
        let (stopped, stop_reason) = oneshot::channel();
        let writer = Self {
            sink,
            len,
            max_bytes,
            stopped: Some(stopped),
        };
        (writer, stop_reason)
    }

    fn stop(&mut self, reason: CompactTreeFailure) {
        if let Some(stopped) = self.stopped.take() {
            let _ = stopped.send(reason);
        }
    }
}

impl<W: TraceSink> Write for BoundedTraceWriter<W> {
    fn write(&mut self, record: &[u8]) -> io::Result<usize> {
        if self.stopped.is_none() {
            return Err(io::Error::other("trace recording stopped"));
        }
        let end = self.len.saturating_add(record.len() as u64);
        if end > self.max_bytes {
            self.stop(CompactTreeFailure::Full);
            return Err(io::Error::other("trace file is full"));
        }
        if let Err(error) = self.sink.write_all(record) {
            // A torn last line would make the whole file unreadable.
            let _ = self.sink.truncate(self.len);
            self.stop(CompactTreeFailure::Write);
            return Err(error);
        }
        self.len = end;
        Ok(record.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sink.flush()
    }
}

/// Open `path` for appending, creating it owner-only (`0600` on Unix).
fn open_trace_file(path: &Path) -> io::Result<(File, u64)> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    let len = file.metadata()?.len();
    Ok((file, len))
}

/// Outcome of building the opt-in compact span-tree layer.
///
/// Like [`TracerInit`], this deliberately does not log: the subscriber does
/// not exist yet when it is built. The caller hands the layer to
/// [`relay_subscriber`] and logs any failure once that is installed.
pub enum CompactTreeInit {
    /// `BUZZ_TRACE_FILE` was unset — nothing is recorded and the subscriber
    /// stack is unchanged.
    Disabled,
    /// Recording is on; the layer appends one folded span tree per root span.
    /// The receiver yields the reason if recording later stops early.
    Enabled(CompactTreeLayer, oneshot::Receiver<CompactTreeFailure>),
    /// Recording was asked for but could not start. Startup continues.
    Failed(CompactTreeFailure),
}

impl CompactTreeInit {
    /// Read `BUZZ_TRACE_*` from the environment and open the trace file.
    pub fn from_env() -> Self {
        Self::classify(TraceConfig::from_env_prefix(COMPACT_TREE_ENV_PREFIX))
    }

    /// Classify a parsed configuration. Taking the `Result` keeps every branch
    /// unit-testable without mutating process environment variables.
    fn classify(config: anyhow::Result<Option<(PathBuf, TraceConfig)>>) -> Self {
        let Ok(config) = config else {
            return Self::Failed(CompactTreeFailure::Setting);
        };
        let Some((path, config)) = config else {
            return Self::Disabled;
        };
        let Ok((file, len)) = open_trace_file(&path) else {
            return Self::Failed(CompactTreeFailure::Open);
        };
        let (writer, stop_reason) = BoundedTraceWriter::new(file, len, COMPACT_TREE_MAX_BYTES);
        Self::Enabled(CompactTreeLayer::new(writer, config), stop_reason)
    }
}

/// Map a `Result<SpanExporter, ExporterBuildError>` to a [`TracerInit`] variant.
///
/// Extracted so the `Err → ExporterBuildFailed` classification can be unit-tested
/// deterministically without relying on SDK behaviour for specific URI inputs.
fn classify_exporter_result(
    result: Result<opentelemetry_otlp::SpanExporter, ExporterBuildError>,
    resource: Resource,
) -> TracerInit {
    match result {
        Ok(exporter) => {
            let provider = SdkTracerProvider::builder()
                .with_resource(resource)
                .with_batch_exporter(exporter)
                .build();
            opentelemetry::global::set_tracer_provider(provider.clone());
            TracerInit::Enabled(provider)
        }
        Err(e) => TracerInit::ExporterBuildFailed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::{trace::TracerProvider as _, KeyValue};
    use opentelemetry_sdk::trace::InMemorySpanExporter;
    use std::{
        io,
        sync::{Arc, Mutex},
    };

    #[test]
    fn only_plain_target_level_directives_use_targets() {
        for plain in [
            "warn",
            "buzz_relay",
            "buzz_relay=info,buzz_db::store=DEBUG,off",
        ] {
            assert!(plain_targets(plain).is_some(), "{plain}");
        }
        for env in [
            "",
            "buzz_relay=info,",
            "buzz_relay=info, sqlx=warn",
            "[conn]=debug",
            "buzz_relay[conn{id=1}]=trace",
            "buzz_relay[{peer}]=debug",
            "buzz_relay=loud",
            "=debug",
            "buzz_relay=info,=debug",
            "buzz_relay=",
            "buzz_relay=info,buzz_datastore=",
        ] {
            assert!(plain_targets(env).is_none(), "{env}");
        }
    }

    // Env vars are process-global — serialize tests that mutate them to prevent
    // cross-test races when the suite runs with multiple threads.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    // Helper: read service.name from the Resource's schema_url-independent KV list.
    fn service_name_from(resource: &Resource) -> Option<String> {
        resource
            .iter()
            .find(|(k, _)| k.as_str() == "service.name")
            .map(|(_, v)| v.to_string())
    }

    #[derive(Clone)]
    struct CapturingWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for CapturingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn trace_context_json_correlates_nested_span_logs() {
        let _tracing = crate::test_support::tracing_dispatch_lock();
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_writer = Arc::clone(&output);
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("trace-context-json-test");
        let context_lookup = TraceContextLookup::default();

        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .event_format(context_lookup.json_formatter(true))
                    .with_writer(move || CapturingWriter(Arc::clone(&output_writer)))
                    .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                        metadata.target() != "stdout_filtered"
                    })),
            )
            .with(
                tracing_opentelemetry::layer()
                    .with_tracer(tracer)
                    .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                        !matches!(metadata.target(), "filtered" | "otel_event_filtered")
                    })),
            )
            .with(
                context_lookup
                    .clone()
                    .with_filter(tracing_subscriber::filter::LevelFilter::OFF),
            );

        tracing::subscriber::with_default(subscriber, || {
            let explicit = tracing::info_span!("explicit");
            let root = tracing::info_span!("root");
            root.in_scope(|| {
                tracing::info!(answer = 42, "root event");
                tracing::info!(
                    trace_id = "event-provided-trace",
                    span_id = "event-provided-span",
                    "colliding-fields event"
                );
                tracing::info!(parent: &explicit, "explicit-parent event");
                tracing::info!(parent: None, "explicit-root event");
                let child = tracing::info_span!("child");
                child.in_scope(|| tracing::info!("child event"));

                let filtered_child = tracing::info_span!(target: "filtered", "filtered-child");
                filtered_child.in_scope(|| tracing::info!("filtered-child event"));
                tracing::info!(
                    parent: &filtered_child,
                    "explicit-filtered-child event"
                );

                let stdout_filtered_child =
                    tracing::info_span!(target: "stdout_filtered", "stdout-filtered-child");
                stdout_filtered_child.in_scope(|| tracing::info!("stdout-filtered-child event"));

                tracing::info!(target: "otel_event_filtered", "otel-filtered event");
            });
            let filtered = tracing::info_span!(target: "filtered", "filtered");
            filtered.in_scope(|| tracing::info!("filtered-span event"));
            tracing::info!("unscoped event");
        });

        provider.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        let root = spans.iter().find(|span| span.name == "root").unwrap();
        let explicit = spans.iter().find(|span| span.name == "explicit").unwrap();
        let child = spans.iter().find(|span| span.name == "child").unwrap();
        let stdout_filtered_child = spans
            .iter()
            .find(|span| span.name == "stdout-filtered-child")
            .unwrap();

        let bytes = output.lock().unwrap().clone();
        let output = String::from_utf8(bytes).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        let logs: Vec<serde_json::Value> = lines
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(logs.len(), 11);
        // The current span appears once, as the last entry of `spans`.
        assert!(logs.iter().all(|log| log.get("span").is_none()), "{logs:?}");

        assert_eq!(logs[0]["message"], "root event");
        assert_eq!(logs[0]["answer"], 42);
        assert_eq!(
            logs[0]["trace_id"],
            root.span_context.trace_id().to_string()
        );
        assert_eq!(logs[0]["span_id"], root.span_context.span_id().to_string());
        assert_eq!(logs[0]["trace_id"].as_str().unwrap().len(), 32);
        assert_eq!(logs[0]["span_id"].as_str().unwrap().len(), 16);

        assert_eq!(logs[1]["message"], "colliding-fields event");
        assert_eq!(
            logs[1]["trace_id"],
            root.span_context.trace_id().to_string()
        );
        assert_eq!(logs[1]["span_id"], root.span_context.span_id().to_string());
        assert_eq!(lines[1].matches("\"trace_id\":").count(), 1);
        assert_eq!(lines[1].matches("\"span_id\":").count(), 1);

        assert_eq!(logs[2]["message"], "explicit-parent event");
        assert_eq!(
            logs[2]["trace_id"],
            explicit.span_context.trace_id().to_string()
        );
        assert_eq!(
            logs[2]["span_id"],
            explicit.span_context.span_id().to_string()
        );

        assert_eq!(logs[3]["message"], "explicit-root event");
        assert!(logs[3].get("trace_id").is_none());
        assert!(logs[3].get("span_id").is_none());

        assert_eq!(logs[4]["message"], "child event");
        assert_eq!(
            logs[4]["trace_id"],
            child.span_context.trace_id().to_string()
        );
        assert_eq!(logs[4]["span_id"], child.span_context.span_id().to_string());
        assert_eq!(logs[0]["trace_id"], logs[4]["trace_id"]);

        assert_eq!(logs[5]["message"], "filtered-child event");
        assert_eq!(
            logs[5]["trace_id"],
            root.span_context.trace_id().to_string()
        );
        assert_eq!(logs[5]["span_id"], root.span_context.span_id().to_string());

        assert_eq!(logs[6]["message"], "explicit-filtered-child event");
        assert_eq!(
            logs[6]["trace_id"],
            root.span_context.trace_id().to_string()
        );
        assert_eq!(logs[6]["span_id"], root.span_context.span_id().to_string());

        assert_eq!(logs[7]["message"], "stdout-filtered-child event");
        assert_eq!(
            logs[7]["trace_id"],
            stdout_filtered_child.span_context.trace_id().to_string()
        );
        assert_eq!(
            logs[7]["span_id"],
            stdout_filtered_child.span_context.span_id().to_string()
        );

        assert_eq!(logs[8]["message"], "otel-filtered event");
        assert_eq!(
            logs[8]["trace_id"],
            root.span_context.trace_id().to_string()
        );
        assert_eq!(logs[8]["span_id"], root.span_context.span_id().to_string());

        assert_eq!(logs[9]["message"], "filtered-span event");
        assert!(logs[9].get("trace_id").is_none());
        assert!(logs[9].get("span_id").is_none());

        assert_eq!(logs[10]["message"], "unscoped event");
        assert!(logs[10].get("trace_id").is_none());
        assert!(logs[10].get("span_id").is_none());
    }

    #[test]
    fn trace_context_lookup_does_not_enable_callsites() {
        let _tracing = crate::test_support::tracing_dispatch_lock();
        let context_lookup = TraceContextLookup::default();
        let subscriber = tracing_subscriber::registry().with(
            context_lookup
                .clone()
                .with_filter(tracing_subscriber::filter::LevelFilter::OFF),
        );

        tracing::subscriber::with_default(subscriber, || {
            assert!(context_lookup
                .dispatch
                .get()
                .and_then(tracing::dispatcher::WeakDispatch::upgrade)
                .is_some());
            assert!(!tracing::enabled!(
                target: "trace_context_lookup_filter_test",
                tracing::Level::ERROR
            ));
        });
    }

    #[test]
    fn test_service_resource_default_when_env_unset() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var("OTEL_SERVICE_NAME");
        std::env::remove_var("OTEL_RESOURCE_ATTRIBUTES");

        let r = service_resource();
        assert_eq!(
            service_name_from(&r).as_deref(),
            Some("buzz-relay"),
            "expected buzz-relay fallback when OTEL_SERVICE_NAME is unset"
        );
    }

    #[test]
    fn test_service_resource_honors_otel_service_name() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("OTEL_SERVICE_NAME", "my-custom-relay");
        std::env::remove_var("OTEL_RESOURCE_ATTRIBUTES");

        let r = service_resource();
        std::env::remove_var("OTEL_SERVICE_NAME");

        assert_eq!(
            service_name_from(&r).as_deref(),
            Some("my-custom-relay"),
            "expected OTEL_SERVICE_NAME to be honoured"
        );
    }

    #[test]
    fn test_service_resource_empty_string_falls_back_to_default() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("OTEL_SERVICE_NAME", "");
        std::env::remove_var("OTEL_RESOURCE_ATTRIBUTES");

        let r = service_resource();
        std::env::remove_var("OTEL_SERVICE_NAME");

        assert_eq!(
            service_name_from(&r).as_deref(),
            Some("buzz-relay"),
            "expected buzz-relay fallback when OTEL_SERVICE_NAME is empty"
        );
    }

    #[test]
    fn test_try_init_tracer_disabled_when_endpoint_unset() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var("OTEL_EXPORTER_OTLP_ENDPOINT");

        let resource = Resource::builder_empty()
            .with_attribute(KeyValue::new("service.name", "test"))
            .build();
        let result = try_init_tracer(resource);

        assert!(
            matches!(result, TracerInit::Disabled),
            "expected Disabled when OTEL_EXPORTER_OTLP_ENDPOINT is unset"
        );
    }

    /// Pin the `Err(ExporterBuildError) → TracerInit::ExporterBuildFailed` mapping
    /// deterministically by synthesising an error value directly, without relying on
    /// SDK/tonic behaviour for a particular URI at build time.
    #[test]
    fn test_classify_exporter_result_maps_err_to_exporter_build_failed() {
        let resource = Resource::builder_empty()
            .with_attribute(KeyValue::new("service.name", "test"))
            .build();

        // Construct a concrete ExporterBuildError variant directly.
        // InvalidUri is available under the grpc-tonic feature we already depend on.
        let err = ExporterBuildError::InvalidUri(
            "bad-scheme://host".to_string(),
            "unsupported scheme".to_string(),
        );
        let result = classify_exporter_result(Err(err), resource);

        assert!(
            matches!(result, TracerInit::ExporterBuildFailed(_)),
            "expected ExporterBuildFailed when classify_exporter_result receives an Err"
        );
    }

    #[test]
    fn compact_tree_is_disabled_until_a_trace_file_is_named() {
        assert!(matches!(
            CompactTreeInit::classify(Ok(None)),
            CompactTreeInit::Disabled
        ));
        assert!(matches!(
            CompactTreeInit::classify(Err(anyhow::anyhow!("bad slow_ms"))),
            CompactTreeInit::Failed(CompactTreeFailure::Setting)
        ));
        assert!(matches!(
            CompactTreeInit::classify(Ok(Some((
                PathBuf::from("/does/not/exist/trace.jsonl"),
                TraceConfig::default(),
            )))),
            CompactTreeInit::Failed(CompactTreeFailure::Open)
        ));
    }

    fn never_slow() -> TraceConfig {
        TraceConfig::default().with_slow(std::time::Duration::from_secs(3600))
    }

    /// Record `body` through the subscriber the relay installs, with stdout
    /// logging off.
    fn record(layer: CompactTreeLayer, body: impl FnOnce()) {
        let _tracing = crate::test_support::tracing_dispatch_lock();
        let subscriber = relay_subscriber(None, Some("off"), None, Some(layer), io::sink);
        tracing::subscriber::with_default(subscriber, body);
    }

    fn record_root(layer: CompactTreeLayer, roots: usize) {
        record(layer, || {
            for _ in 0..roots {
                tracing::info_span!("root").in_scope(|| {});
            }
        });
    }

    #[test]
    fn compact_tree_records_a_folded_span_tree_and_redacts_field_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("trace.jsonl");
        let CompactTreeInit::Enabled(layer, mut stop_reason) =
            CompactTreeInit::classify(Ok(Some((path.clone(), never_slow()))))
        else {
            panic!("recording must start");
        };
        record(layer, || {
            let _conn = tracing::info_span!("conn", pubkey = "npub1deadbeef").entered();
            for _ in 0..3 {
                let _event = tracing::debug_span!("store_event").entered();
            }
            let _publish = tracing::info_span!("publish").entered();
            tracing::error!("rejected");
        });
        assert!(stop_reason.try_recv().is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("metadata").permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
        let line = std::fs::read_to_string(&path).expect("trace file");
        assert!(!line.contains("npub1deadbeef"), "{line}");
        let records = spanshot::read_traces(&path).expect("parse traces");
        let [record] = records.as_slice() else {
            panic!("expected one root trace: {records:?}");
        };
        assert_eq!(record.root.name, "conn");
        assert_eq!(record.root.fields["pubkey"], "str(13)");
        // Quiet siblings folded into one counted group; the errored span did not.
        let folded = record
            .root
            .children
            .iter()
            .find(|child| child.name() == "store_event")
            .expect("store_event group");
        assert_eq!(folded.calls(), 3);
        assert!(record.root.has_error(), "{record:?}");
    }

    #[test]
    fn compact_tree_stops_before_the_record_that_would_pass_the_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("trace.jsonl");
        // An earlier recording: its bytes count toward the limit.
        let (file, len) = open_trace_file(&path).expect("open");
        assert_eq!(len, 0);
        let (writer, _) = BoundedTraceWriter::new(file, len, u64::MAX);
        record_root(CompactTreeLayer::new(writer, never_slow()), 1);

        let (file, existing) = open_trace_file(&path).expect("reopen");
        assert!(existing > 0);
        // Room for one more record of up to twice this size, never for three.
        let max_bytes = existing * 3;
        let (writer, mut stop_reason) = BoundedTraceWriter::new(file, existing, max_bytes);
        record_root(CompactTreeLayer::new(writer, never_slow()), 20);

        assert_eq!(stop_reason.try_recv(), Ok(CompactTreeFailure::Full));
        assert!(std::fs::metadata(&path).expect("metadata").len() <= max_bytes);
        let kept = spanshot::read_traces(&path).expect("every kept line parses");
        assert!((2..=4).contains(&kept.len()), "{}", kept.len());
    }

    #[test]
    fn bounded_trace_writer_accepts_an_exact_fit_and_nothing_after_it_stops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("trace.jsonl");
        std::fs::write(&path, "old\n").expect("seed");
        let (file, len) = open_trace_file(&path).expect("open");
        let (mut writer, mut stop_reason) = BoundedTraceWriter::new(file, len, 8);
        writer.write_all(b"new\n").expect("exact fit");
        assert!(stop_reason.try_recv().is_err());
        writer.write_all(b"past\n").expect_err("over the limit");
        assert_eq!(stop_reason.try_recv(), Ok(CompactTreeFailure::Full));
        writer.write_all(b"x").expect_err("stays stopped");
        assert_eq!(std::fs::read(&path).expect("read"), b"old\nnew\n");
    }

    /// A volume that runs out of space partway through a record.
    struct FillingVolume {
        file: File,
        free: usize,
    }

    impl Write for FillingVolume {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.free == 0 {
                return Err(io::ErrorKind::StorageFull.into());
            }
            let written = self.file.write(&bytes[..bytes.len().min(self.free)])?;
            self.free -= written;
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    impl TraceSink for FillingVolume {
        fn truncate(&mut self, len: u64) -> io::Result<()> {
            // Space comes back, but recording must not resume with a gap.
            self.free = usize::MAX;
            self.file.truncate(len)
        }
    }

    #[test]
    fn compact_tree_write_failure_stops_recording_and_leaves_whole_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("trace.jsonl");
        let (file, len) = open_trace_file(&path).expect("open");
        let (writer, _) = BoundedTraceWriter::new(file, len, u64::MAX);
        record_root(CompactTreeLayer::new(writer, never_slow()), 1);

        let (file, len) = open_trace_file(&path).expect("reopen");
        // One record fits; a later one is torn.
        let free = usize::try_from(len).expect("small file") * 5 / 2;
        let (writer, mut stop_reason) =
            BoundedTraceWriter::new(FillingVolume { file, free }, len, u64::MAX);
        record_root(CompactTreeLayer::new(writer, never_slow()), 20);

        assert_eq!(stop_reason.try_recv(), Ok(CompactTreeFailure::Write));
        let kept = spanshot::read_traces(&path).expect("no torn line remains");
        assert!((2..=5).contains(&kept.len()), "{}", kept.len());
    }
}
