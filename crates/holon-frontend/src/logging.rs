//! Unified logging via `HOLON_LOG` environment variable.
//!
//! Format: comma-separated destinations, optionally suffixed with `:json` for
//! structured JSON output:
//!
//! - `stderr` — human-readable `fmt` layer to stderr (default if unset)
//! - `stdout` — human-readable `fmt` layer to stdout
//! - `file:///path/to/log` — human-readable `fmt` layer to file (no ANSI)
//! - `stderr:json` — JSON lines to stderr
//! - `file:///path/to/log:json` — JSON lines to file
//! - `otlp` — OpenTelemetry OTLP exporter (reads `OTEL_EXPORTER_OTLP_ENDPOINT`,
//!   default `http://localhost:4318`)
//!
//! Examples:
//! ```text
//! HOLON_LOG=stderr                          # default
//! HOLON_LOG=stdout,otlp                     # human on stdout + structured to collector
//! HOLON_LOG=file:///tmp/holon.log,otlp      # file + collector
//! HOLON_LOG=file:///tmp/holon.json:json     # JSON to file (for analysis scripts)
//! HOLON_LOG=stderr:json                     # JSON to stderr
//! HOLON_LOG=otlp                            # collector only
//! ```
//!
//! `RUST_LOG` controls filtering for all destinations, under a fixed cap that
//! no `RUST_LOG` directive raises: the rmcp modules that print whole MCP
//! messages stay at `warn`, and the `holon_latency` target is held at `warn`
//! unless `HOLON_LATENCY_SLO=1` or an explicit `RUST_LOG` directive names it.
//! Its events are INFO-level (they must survive
//! `tracing/release_max_level_info` in release builds) and would otherwise be
//! printed by the workspace-wide `holon=info` directive.
// TODO: Why is this in holon-frontend? Logging is not frontend-specific. Is
// there a duplicate implementation outside of holon-frontend?
use tracing::Level;
use tracing::Metadata;
use tracing::Subscriber;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::FilterExt;
use tracing_subscriber::filter::FilterFn;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::Filter;
use tracing_subscriber::layer::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const HOLON_LOG_ENV: &str = "HOLON_LOG";
const DEFAULT_FILTER: &str = "holon_gpui=info,holon=info,holon_tui=info";
const LATENCY_TARGET: &str = "holon_latency";
/// rmcp modules that print whole MCP messages, tool arguments and results
/// included, below `warn`: an op's secret params would reach the log.
const MESSAGE_PRINTING_TARGETS: [&str; 2] = [
    "rmcp::service",
    "rmcp::transport::streamable_http_server::tower",
];

/// Initialize tracing from `HOLON_LOG` env var.
///
/// Call once at startup. The returned guard keeps file handles and OTel
/// providers alive — drop it to flush and shut down.
pub fn init() -> LogGuard {
    let destinations = parse_destinations();
    init_with_destinations(&destinations)
}

/// Initialize with an explicit destination string (for programmatic use).
pub fn init_from(spec: &str) -> LogGuard {
    let destinations: Vec<LogDest> = spec.split(',').map(parse_single_dest).collect();
    init_with_destinations(&destinations)
}

pub struct LogGuard {
    #[cfg(not(target_arch = "wasm32"))]
    _file_guards: Vec<tracing_appender::non_blocking::WorkerGuard>,
    #[cfg(feature = "chrome-trace")]
    _chrome_trace_guard: Option<crate::memory_monitor::chrome_trace::FlushGuard>,
}

/// The per-stage `holon_latency` events are emitted at INFO so they survive
/// `tracing/release_max_level_info` (see [`latency_events_enabled`]). INFO also
/// means the workspace-wide `holon=info` directive would print all of them by
/// default — hundreds per boot — so the target is held at `warn` unless the
/// opt-in is on. An explicit `holon_latency` directive in `RUST_LOG` always
/// wins.
fn env_filter<S: Subscriber>() -> impl Filter<S> {
    layer_filter(&rust_log_or(DEFAULT_FILTER), latency_events_enabled())
}

/// The single filter-building entry point, as a global layer: `RUST_LOG` when
/// set, else `default_spec`, always under [`event_cap`].
///
/// Every subscriber in the workspace must go through this — a self-built
/// `EnvFilter` inherits none of the above and floods its output with the INFO
/// stage events. Enforced by
/// `latency_target_is_suppressed_by_every_filter_builder`.
pub fn env_filter_with_default<S: Subscriber>(default_spec: &str) -> impl Layer<S> {
    global_filter(&rust_log_or(default_spec), latency_events_enabled())
}

fn rust_log_or(default_spec: &str) -> String {
    std::env::var("RUST_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_spec.to_string())
}

/// The filter of one destination layer, from the `RUST_LOG` value `base`.
fn layer_filter<S: Subscriber>(base: &str, latency_on: bool) -> impl Filter<S> {
    let (env, cap) = capped(base, latency_on);
    env.and(cap)
}

/// The same filter, installed as a global layer of a subscriber.
fn global_filter<S: Subscriber>(base: &str, latency_on: bool) -> impl Layer<S> {
    let (env, cap) = capped(base, latency_on);
    env.and_then(cap)
}

fn capped(base: &str, latency_on: bool) -> (EnvFilter, FilterFn<impl Fn(&Metadata<'_>) -> bool>) {
    let env = spec_filter(base, latency_on);
    let hint = env
        .max_level_hint()
        .expect("an EnvFilter always gives a level hint");
    (env, event_cap(base, latency_on, hint))
}

/// The ceiling that `filter_spec` cannot give: an `EnvFilter` enables an
/// event when ANY directive does, and a span directive in `RUST_LOG` enables
/// every event inside its span. This filter is ANDed with it and never reads
/// a directive, so no `RUST_LOG` value raises a target it caps. Spans pass: a
/// span directive must still reach the other targets inside rmcp's spans.
///
/// `hint` is the `EnvFilter`'s own: global layers combine level hints by max,
/// and a wider hint lets spans that `RUST_LOG` leaves disabled start to
/// filter events.
fn event_cap(
    base: &str,
    latency_on: bool,
    hint: LevelFilter,
) -> FilterFn<impl Fn(&Metadata<'_>) -> bool> {
    let latency_capped = !latency_on && !names_latency_target(base);
    tracing_subscriber::filter::filter_fn(move |meta| {
        let target = meta.target();
        let capped =
            prints_messages(target) || (latency_capped && target.starts_with(LATENCY_TARGET));
        hint >= *meta.level() && !(meta.is_event() && capped && *meta.level() > Level::WARN)
    })
    .with_max_level_hint(hint)
}

/// The filter of the trace-file layer, which records every event with its
/// fields and reads no `RUST_LOG`.
#[cfg(any(test, feature = "chrome-trace"))]
fn trace_file_filter<S: Subscriber>() -> impl Filter<S> {
    tracing_subscriber::filter::filter_fn(|meta| {
        !(meta.is_event() && prints_messages(meta.target()) && *meta.level() > Level::WARN)
    })
}

fn prints_messages(target: &str) -> bool {
    MESSAGE_PRINTING_TARGETS
        .iter()
        .any(|t| target.starts_with(t))
}

fn spec_filter(base: &str, latency_on: bool) -> EnvFilter {
    let spec = filter_spec(base, latency_on);
    EnvFilter::builder()
        .parse(&spec)
        .unwrap_or_else(|e| panic!("invalid RUST_LOG filter '{spec}': {e}"))
}

/// The floor: these directives keep the capped targets' `warn` events visible.
fn filter_spec(base: &str, latency_on: bool) -> String {
    // Appended last: a later directive for the same target replaces an
    // earlier one, so no `RUST_LOG` target directive lowers these.
    let forced = MESSAGE_PRINTING_TARGETS
        .map(|t| format!("{t}=warn"))
        .join(",");
    if names_latency_target(base) {
        return format!("{base},{forced}");
    }
    // `warn` rather than `off`: the target also carries fail-loud disclosures
    // (`stage=e2e_expired`), which must stay visible without the opt-in.
    let level = if latency_on { "info" } else { "warn" };
    format!("{base},{LATENCY_TARGET}={level},{forced}")
}

/// Whether `spec` already carries a directive FOR the target — a per-directive
/// check, so a span or field name that merely contains the string does not
/// silently disable the default.
fn names_latency_target(spec: &str) -> bool {
    spec.split(',').any(|directive| {
        let target = directive.split('=').next().unwrap_or_default();
        let target = target.split('[').next().unwrap_or_default();
        target.trim() == LATENCY_TARGET
    })
}

/// Whether the `holon_latency` stage events reach the log. Opt-in via
/// `HOLON_LATENCY_SLO` in every profile — the events are INFO-level, so
/// gating them on `debug_assertions` (the way the oracle LAYER is gated)
/// would flood the default dev log with per-batch timing lines.
fn latency_events_enabled() -> bool {
    matches!(
        std::env::var("HOLON_LATENCY_SLO").as_deref(),
        Ok("1") | Ok("true") | Ok("on")
    )
}

/// Whether to install the live latency-SLO oracle layer. `HOLON_ORACLES=off`
/// opts out everywhere. Otherwise on by default in debug; in release it is
/// opt-in via `HOLON_LATENCY_SLO` (`1`/`true`/`on`) so dogfooding a release
/// build can still surface SLO breaches.
fn latency_slo_enabled() -> bool {
    if !holon_oracles::OracleMode::from_env().enabled() {
        return false;
    }
    if cfg!(debug_assertions) {
        return true;
    }
    matches!(
        std::env::var("HOLON_LATENCY_SLO").as_deref(),
        Ok("1") | Ok("true") | Ok("on")
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogFormat {
    Human,
    Json,
}

#[derive(Debug)]
enum LogDest {
    Stderr(LogFormat),
    Stdout(LogFormat),
    File(String, LogFormat),
    #[cfg(feature = "otel")]
    Otlp,
}

fn parse_destinations() -> Vec<LogDest> {
    match std::env::var(HOLON_LOG_ENV) {
        Ok(val) if !val.is_empty() => val.split(',').map(parse_single_dest).collect(),
        _ => vec![LogDest::Stderr(LogFormat::Human)],
    }
}

fn parse_single_dest(s: &str) -> LogDest {
    let s = s.trim();

    // Handle file:// destinations — the :json suffix comes after the path
    if let Some(rest) = s.strip_prefix("file://") {
        return if let Some(path) = rest.strip_suffix(":json") {
            LogDest::File(path.to_string(), LogFormat::Json)
        } else {
            LogDest::File(rest.to_string(), LogFormat::Human)
        };
    }

    match s {
        "stderr" => LogDest::Stderr(LogFormat::Human),
        "stderr:json" => LogDest::Stderr(LogFormat::Json),
        "stdout" => LogDest::Stdout(LogFormat::Human),
        "stdout:json" => LogDest::Stdout(LogFormat::Json),
        #[cfg(feature = "otel")]
        "otlp" => LogDest::Otlp,
        #[cfg(not(feature = "otel"))]
        "otlp" => panic!("HOLON_LOG=otlp requires the 'otel' cargo feature"),
        other => panic!("Unknown HOLON_LOG destination: '{other}'"),
    }
}

fn init_with_destinations(destinations: &[LogDest]) -> LogGuard {
    #[cfg(not(target_arch = "wasm32"))]
    let mut file_guards = Vec::new();
    let mut layers: Vec<Box<dyn Layer<tracing_subscriber::Registry> + Send + Sync>> = Vec::new();

    for dest in destinations {
        match dest {
            LogDest::Stderr(LogFormat::Human) => {
                layers.push(Box::new(
                    fmt::layer()
                        .with_writer(std::io::stderr)
                        .with_ansi(true)
                        .with_filter(env_filter()),
                ));
            }
            LogDest::Stderr(LogFormat::Json) => {
                layers.push(Box::new(
                    fmt::layer()
                        .json()
                        .with_span_list(true)
                        .with_writer(std::io::stderr)
                        .with_filter(env_filter()),
                ));
            }
            LogDest::Stdout(LogFormat::Human) => {
                layers.push(Box::new(
                    fmt::layer()
                        .with_writer(std::io::stdout)
                        .with_ansi(true)
                        .with_filter(env_filter()),
                ));
            }
            LogDest::Stdout(LogFormat::Json) => {
                layers.push(Box::new(
                    fmt::layer()
                        .json()
                        .with_span_list(true)
                        .with_writer(std::io::stdout)
                        .with_filter(env_filter()),
                ));
            }
            // wasm32 has no writer thread and no filesystem to write to, so the
            // request is unsatisfiable rather than degraded. Panicking matches
            // the two arms below (`otlp` without the feature, unknown
            // destination) and is the only disclosure that survives
            // wasm32-unknown-unknown, where stderr is a discard sink.
            #[cfg(target_arch = "wasm32")]
            LogDest::File(path, _) => {
                panic!("HOLON_LOG=file://{path} is unavailable on wasm32: no file logging");
            }
            #[cfg(not(target_arch = "wasm32"))]
            LogDest::File(path, format) => {
                // Append-only: a second instance or a relaunch must not erase
                // the log of the run before it.
                let mut options = std::fs::OpenOptions::new();
                options.create(true).append(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let file = options
                    .open(path)
                    .unwrap_or_else(|e| panic!("Cannot open log file '{path}': {e}"));
                let (non_blocking, guard) = tracing_appender::non_blocking(file);
                file_guards.push(guard);
                match format {
                    LogFormat::Human => {
                        layers.push(Box::new(
                            fmt::layer()
                                .with_writer(non_blocking)
                                .with_ansi(false)
                                .with_filter(env_filter()),
                        ));
                    }
                    LogFormat::Json => {
                        layers.push(Box::new(
                            fmt::layer()
                                .json()
                                .with_span_list(true)
                                .with_writer(non_blocking)
                                .with_filter(env_filter()),
                        ));
                    }
                }
            }
            #[cfg(feature = "otel")]
            LogDest::Otlp => {
                layers.push(Box::new(init_otlp_layer().with_filter(env_filter())));
            }
        }
    }

    // tokio-console async-stall profiler. `spawn()` starts the gRPC aggregator
    // on its own background thread so the `tokio-console` CLI can attach. Only
    // records task busy/idle data when built with `--cfg tokio_unstable` (plus
    // tokio's `tracing` feature, pulled in by the `tokio-console` cargo
    // feature). Bind address overridable via `TOKIO_CONSOLE_BIND`.
    #[cfg(feature = "tokio-console")]
    layers.push(Box::new(
        console_subscriber::ConsoleLayer::builder()
            .with_default_env()
            .spawn(),
    ));

    #[cfg(feature = "chrome-trace")]
    let (chrome_layer, chrome_guard) = crate::memory_monitor::chrome_trace::layer();

    // Live-oracle latency SLO: watch the existing `holon_latency` stage events
    // (dispatch/rows always; projection when CRDT is on); a stage slower than
    // the SLO becomes a violation (banner + error log). Always compiled;
    // enabled by default in debug, opt-in in release via `HOLON_LATENCY_SLO=1`
    // so dogfooding a release build can still catch SLO breaches.
    // HOLON_ORACLES=off opts out everywhere; HOLON_ORACLES_SLO_MS tunes.
    if latency_slo_enabled() {
        layers.push(Box::new(holon_oracles::latency::LatencySloLayer::from_env()));
    }

    let registry = tracing_subscriber::registry().with(layers);

    #[cfg(feature = "chrome-trace")]
    registry
        .with(chrome_layer.with_filter(trace_file_filter()))
        .init();

    #[cfg(not(feature = "chrome-trace"))]
    registry.init();

    install_panic_hook();

    LogGuard {
        #[cfg(not(target_arch = "wasm32"))]
        _file_guards: file_guards,
        #[cfg(feature = "chrome-trace")]
        _chrome_trace_guard: Some(chrome_guard),
    }
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic".to_string()
        };

        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());

        tracing::error!(panic.payload = %payload, panic.location = %location, "PANIC: {payload}");

        default_hook(info);
    }));
}

#[cfg(feature = "otel")]
fn init_otlp_layer() -> impl tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync {
    use opentelemetry::KeyValue;
    use opentelemetry::global;
    use opentelemetry_otlp::WithExportConfig;
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::trace::SdkTracerProvider;

    let service_name = std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "holon".to_string());

    let base_endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .unwrap_or_else(|_| "http://localhost:4318".to_string());
    let base_endpoint = base_endpoint.trim_end_matches('/').to_string();
    let traces_endpoint = format!("{base_endpoint}/v1/traces");

    let resource = Resource::builder_empty()
        .with_attributes(vec![KeyValue::new("service.name", service_name.clone())])
        .build();

    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(traces_endpoint)
        .build()
        .expect("Failed to build OTLP trace exporter");

    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build();

    global::set_tracer_provider(provider);

    let tracer = global::tracer(Box::leak(service_name.into_boxed_str()) as &'static str);
    tracing_opentelemetry::OpenTelemetryLayer::new(tracer)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use tracing::Subscriber;
    use tracing_subscriber::layer::Context;
    use tracing_subscriber::layer::Layer;
    use tracing_subscriber::prelude::*;

    use super::DEFAULT_FILTER;
    use super::EnvFilter;
    use super::filter_spec;

    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<String>>>);

    impl<S: Subscriber> Layer<S> for Seen {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            self.0
                .lock()
                .expect("seen lock")
                .push(event.metadata().target().to_string());
        }
    }

    /// Emit one INFO event per target through `spec`; report what survived.
    fn targets_passing(spec: &str, targets: &[&str]) -> Vec<String> {
        let seen = Seen::default();
        let subscriber =
            tracing_subscriber::registry().with(seen.clone().with_filter(EnvFilter::new(spec)));
        tracing::subscriber::with_default(subscriber, || {
            for t in targets {
                match *t {
                    "holon_latency" => tracing::info!(target: "holon_latency", stage = "x"),
                    "holon_latency@warn" => tracing::warn!(target: "holon_latency", stage = "x"),
                    "holon_core" => tracing::info!(target: "holon_core", "x"),
                    other => panic!("unhandled probe target {other}"),
                }
            }
        });
        let out = seen.0.lock().expect("seen lock").clone();
        out
    }

    /// The default (opt-out) log keeps its volume: the stage events are INFO
    /// now, and the workspace-wide `holon=info` directive would otherwise print
    /// them all. The target's fail-loud `warn!` disclosures still get through.
    #[test]
    fn default_drops_the_stage_events_but_keeps_warnings() {
        let spec = filter_spec(DEFAULT_FILTER, false);
        let probes = &["holon_latency", "holon_core", "holon_latency@warn"];
        let passed = targets_passing(&spec, probes);
        let expected = vec!["holon_core".to_string(), "holon_latency".to_string()];
        assert_eq!(passed, expected, "spec: {spec}");
    }

    /// With the opt-in the events reach the log — the point of
    /// `HOLON_LATENCY_SLO=1` on a release build.
    #[test]
    fn latency_target_passes_under_the_opt_in() {
        let spec = filter_spec(DEFAULT_FILTER, true);
        let passed = targets_passing(&spec, &["holon_latency"]);
        assert_eq!(passed, vec!["holon_latency".to_string()], "spec: {spec}");
    }

    /// An explicit directive is the user's call, opt-in or not.
    #[test]
    fn explicit_rust_log_directive_wins() {
        let base = "warn,holon_latency=info";
        let passed = targets_passing(&filter_spec(base, false), &["holon_latency"]);
        assert_eq!(passed, vec!["holon_latency".to_string()]);
    }

    /// Only a directive whose TARGET is the latency target counts as explicit —
    /// a span or field of that name, or a longer target, must not disable the
    /// default suppression.
    #[test]
    fn a_mere_mention_of_the_target_is_not_a_directive() {
        for base in ["info[holon_latency]=debug", "holon_latency_probe=debug"] {
            let spec = filter_spec(base, false);
            assert!(spec.contains(",holon_latency=warn,"), "spec: {spec}");
        }
    }

    /// The two spans rmcp runs its request loop in, as rmcp declares them
    /// (`serve_inner` in rmcp's service module, the session span in its
    /// streamable HTTP server).
    #[derive(Clone, Copy, Debug)]
    enum Scope {
        Outside,
        ServeInner,
        Session,
        SessionThenServeInner,
    }

    const SCOPES: [Scope; 4] = [
        Scope::Outside,
        Scope::ServeInner,
        Scope::Session,
        Scope::SessionThenServeInner,
    ];

    fn in_scope(scope: Scope, f: impl FnOnce()) {
        let serve = || tracing::info_span!(target: "rmcp::service", "serve_inner");
        let session = || {
            tracing::info_span!(
                target: "rmcp::transport::streamable_http_server::session::local",
                "streamable_http_session",
                id = "session-1"
            )
        };
        match scope {
            Scope::Outside => f(),
            Scope::ServeInner => serve().in_scope(f),
            Scope::Session => session().in_scope(f),
            Scope::SessionThenServeInner => session().in_scope(|| serve().in_scope(f)),
        }
    }

    /// Where the filter sits: on the destination layer, or as a global layer.
    #[derive(Clone, Copy, Debug)]
    enum Form {
        PerLayer,
        Global,
    }

    #[derive(Clone, Default)]
    struct Leveled(Arc<Mutex<Vec<String>>>);

    impl<S: Subscriber> Layer<S> for Leveled {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            let meta = event.metadata();
            self.0
                .lock()
                .expect("seen lock")
                .push(format!("{}@{}", meta.target(), meta.level()));
        }
    }

    /// Every probe event that reaches the destination inside `scope`, as
    /// `target@level`.
    fn probes_passing(
        subscriber: impl Subscriber + Send + Sync,
        seen: &Leveled,
        scope: Scope,
    ) -> Vec<String> {
        tracing::subscriber::with_default(subscriber, || {
            in_scope(scope, || {
                for_each_message_printing_level();
                tracing::debug!(target: "rmcp::handler::server", "x");
                tracing::info!(target: "holon_latency", stage = "x");
                tracing::warn!(target: "holon_latency", stage = "x");
            })
        });
        let out = seen.0.lock().expect("seen lock").clone();
        out
    }

    fn for_each_message_printing_level() {
        tracing::trace!(target: "rmcp::service", "x");
        tracing::debug!(target: "rmcp::service", "x");
        tracing::info!(target: "rmcp::service", "x");
        tracing::warn!(target: "rmcp::service", "x");
        tracing::trace!(target: "rmcp::transport::streamable_http_server::tower", "x");
        tracing::debug!(target: "rmcp::transport::streamable_http_server::tower", "x");
        tracing::info!(target: "rmcp::transport::streamable_http_server::tower", "x");
        tracing::warn!(target: "rmcp::transport::streamable_http_server::tower", "x");
    }

    fn production_passing(
        form: Form,
        rust_log: &str,
        latency_on: bool,
        scope: Scope,
    ) -> Vec<String> {
        let seen = Leveled::default();
        match form {
            Form::PerLayer => {
                let filter = super::layer_filter(rust_log, latency_on);
                let subscriber =
                    tracing_subscriber::registry().with(seen.clone().with_filter(filter));
                probes_passing(subscriber, &seen, scope)
            }
            Form::Global => {
                let filter = super::global_filter(rust_log, latency_on);
                let subscriber = tracing_subscriber::registry()
                    .with(filter)
                    .with(seen.clone());
                probes_passing(subscriber, &seen, scope)
            }
        }
    }

    /// What `RUST_LOG` alone lets through in the same form, by
    /// tracing-subscriber's own rules.
    fn rust_log_alone_passing(form: Form, rust_log: &str, scope: Scope) -> Vec<String> {
        let seen = Leveled::default();
        let filter = EnvFilter::builder()
            .parse(rust_log)
            .unwrap_or_else(|e| panic!("drawn RUST_LOG '{rust_log}' does not parse: {e}"));
        match form {
            Form::PerLayer => {
                let subscriber =
                    tracing_subscriber::registry().with(seen.clone().with_filter(filter));
                probes_passing(subscriber, &seen, scope)
            }
            Form::Global => {
                let subscriber = tracing_subscriber::registry()
                    .with(filter)
                    .with(seen.clone());
                probes_passing(subscriber, &seen, scope)
            }
        }
    }

    /// Under any `RUST_LOG`, in or out of rmcp's spans: the two
    /// message-printing rmcp modules print `warn` and nothing below it; the
    /// `holon_latency` stage events print only under the opt-in or a
    /// `RUST_LOG` directive for that target; every other target follows
    /// `RUST_LOG` alone.
    fn capped_case(
        rust_log: &str,
        latency_on: bool,
        form: Form,
    ) -> Result<(), proptest::test_runner::TestCaseError> {
        let mut violations = Vec::new();
        for scope in SCOPES {
            let passed = production_passing(form, rust_log, latency_on, scope);
            let alone = rust_log_alone_passing(form, rust_log, scope);
            let passes = |event: &str| passed.iter().any(|p| p == event);
            let mut expect = |event: String, want: bool| {
                if passes(&event) != want {
                    let verb = if want { "is dropped" } else { "passes" };
                    violations.push(format!("{event} {verb} in {scope:?}"));
                }
            };
            for target in super::MESSAGE_PRINTING_TARGETS {
                for level in ["TRACE", "DEBUG", "INFO"] {
                    expect(format!("{target}@{level}"), false);
                }
                expect(format!("{target}@WARN"), true);
            }
            let follows_rust_log = |event: &str| alone.iter().any(|p| p == event);
            let other = "rmcp::handler::server@DEBUG";
            expect(other.to_string(), follows_rust_log(other));
            for (event, outside_the_cap) in [
                ("holon_latency@INFO", latency_on),
                ("holon_latency@WARN", true),
            ] {
                let want = if super::names_latency_target(rust_log) {
                    follows_rust_log(event)
                } else {
                    outside_the_cap
                };
                expect(event.to_string(), want);
            }
        }
        proptest::prop_assert!(
            violations.is_empty(),
            "RUST_LOG={:?} latency_on={} {:?}: {}",
            rust_log,
            latency_on,
            form,
            violations.join("; ")
        );
        Ok(())
    }

    #[test]
    fn rust_log_cannot_raise_the_capped_targets_fixed_cases() {
        let fixed = [
            "debug",
            "rmcp=trace",
            "[serve_inner]=debug",
            "[streamable_http_session]=trace",
            "[{id}]=debug",
            "[serve_inner]=info,holon=info",
            "[serve_inner]=trace",
            "error,[serve_inner]=warn,holon_latency=error",
            "[serve_inner]=warn,holon_latency=error",
        ];
        let mut failures = Vec::new();
        for rust_log in fixed {
            for latency_on in [false, true] {
                for form in [Form::PerLayer, Form::Global] {
                    if let Err(e) = capped_case(rust_log, latency_on, form) {
                        failures.push(e.to_string());
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The trace file reads no `RUST_LOG`: in every scope it drops exactly the
    /// message-printing events below `warn`.
    #[test]
    fn trace_file_drops_only_the_message_printing_events() {
        let mut want: Vec<String> = super::MESSAGE_PRINTING_TARGETS
            .iter()
            .map(|t| format!("{t}@WARN"))
            .chain(
                [
                    "rmcp::handler::server@DEBUG",
                    "holon_latency@INFO",
                    "holon_latency@WARN",
                ]
                .map(String::from),
            )
            .collect();
        want.sort();
        for scope in SCOPES {
            let seen = Leveled::default();
            let subscriber = tracing_subscriber::registry()
                .with(seen.clone().with_filter(super::trace_file_filter()));
            let mut passed = probes_passing(subscriber, &seen, scope);
            passed.sort();
            assert_eq!(passed, want, "trace file in {scope:?}");
        }
    }

    /// Directives of every kind `RUST_LOG` accepts: a bare level, a target,
    /// a span (by name, by field, or both), each at every level.
    fn rust_log() -> impl proptest::strategy::Strategy<Value = String> {
        use proptest::prelude::*;
        let level = prop::sample::select(vec!["trace", "debug", "info", "warn", "error", "off"]);
        let target = prop::sample::select(vec![
            "",
            "rmcp",
            "rmcp::service",
            "rmcp::transport",
            "rmcp::transport::streamable_http_server::tower",
            "rmcp::handler",
            "holon",
            "holon_latency",
        ]);
        let span = prop::sample::select(vec![
            "",
            "[serve_inner]",
            "[streamable_http_session]",
            "[{id}]",
            "[streamable_http_session{id}]",
        ]);
        let directive =
            (target, span, level).prop_map(|(target, span, level)| match (target, span) {
                ("", "") => level.to_string(),
                (target, span) => format!("{target}{span}={level}"),
            });
        prop::collection::vec(directive, 1..5).prop_map(|d| d.join(","))
    }

    fn form() -> impl proptest::strategy::Strategy<Value = Form> {
        proptest::prop_oneof![
            proptest::strategy::Just(Form::PerLayer),
            proptest::strategy::Just(Form::Global)
        ]
    }

    proptest::proptest! {
        #[test]
        fn rust_log_cannot_raise_the_capped_targets(
            rust_log in rust_log(),
            latency_on in proptest::prelude::any::<bool>(),
            form in form(),
        ) {
            capped_case(&rust_log, latency_on, form)?;
        }
    }
}
