//! Interception of the Rust `log` crate, `tracing` events, and captured warnings.
//!
//! Mirrors Python `loggair.intercept`:
//! - `InterceptMode::Full` (default): installs `loggair`'s global `log::Log` bridge
//!   and (if not yet set) a `tracing` subscriber routing all third-party crate logs
//!   into Loggair.
//! - `InterceptMode::Coexist`: attaches `loggair`'s `log` bridge alongside an
//!   application's own `tracing` subscriber (via [`LoggairLayer`]) without replacing
//!   its global subscriber.
//! - `InterceptMode::Off`: disables interception completely.
//!
//! Chronically chatty HTTP/runtime crates (`hyper`, `reqwest`, `h2`, `rustls`, `ureq`,
//! `tokio_util`, `mio`, `want`) default to `WARNING` at the interception gate, unless
//! targeted by a user `module_levels` rule (which lifts the gate so per-sink filters
//! decide) or listed in `intercept_exclude`.

use std::fmt;
use std::sync::{Arc, LazyLock, Once};

use arc_swap::ArcSwap;
use indexmap::IndexMap;
use serde_json::Value;
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::Context as LayerContext;
use tracing_subscriber::Layer;

use crate::level::Level;
use crate::settings::{normalize_module_name, InterceptMode};

/// Default third-party crate targets gated at `WARNING` unless overridden by `module_levels`.
pub const DEFAULT_THIRD_PARTY_TARGETS: &[&str] = &[
    "asyncio",
    "datasets",
    "filelock",
    "h2",
    "httpx",
    "hyper",
    "mio",
    "reqwest",
    "rustls",
    "tokio_util",
    "ureq",
    "urllib3",
    "want",
];

#[derive(Debug, Clone)]
struct InterceptState {
    active: bool,
    mode: InterceptMode,
    exclude: Vec<String>,
    module_prefixes: Vec<String>,
    capture_warnings: bool,
}

impl Default for InterceptState {
    fn default() -> Self {
        Self {
            active: false,
            mode: InterceptMode::Off,
            exclude: Vec::new(),
            module_prefixes: Vec::new(),
            capture_warnings: false,
        }
    }
}

static INTERCEPT_STATE: LazyLock<ArcSwap<InterceptState>> =
    LazyLock::new(|| ArcSwap::from_pointee(InterceptState::default()));

static LOG_BRIDGE_INIT: Once = Once::new();
static TRACING_GLOBAL_INIT: Once = Once::new();

fn rule_touches(prefix: &str, name: &str) -> bool {
    prefix == name
        || prefix
            .strip_prefix(name)
            .is_some_and(|rest| rest.starts_with('.'))
        || name
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'))
}

fn is_excluded(normalized_name: &str, exclude: &[String]) -> bool {
    exclude.iter().any(|p| {
        normalized_name == p
            || normalized_name
                .strip_prefix(p.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

fn passes_third_party_gate(normalized_name: &str, level: Level, state: &InterceptState) -> bool {
    for &chatty in DEFAULT_THIRD_PARTY_TARGETS {
        let matches_chatty = normalized_name == chatty
            || normalized_name
                .strip_prefix(chatty)
                .is_some_and(|rest| rest.starts_with('.'));
        if matches_chatty {
            let user_tuned = state
                .module_prefixes
                .iter()
                .any(|p| rule_touches(p, chatty) || rule_touches(p, normalized_name));
            if !user_tuned && level < Level::Warning {
                return false;
            }
            break;
        }
    }
    true
}

struct StdLogBridge;

impl log::Log for StdLogBridge {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        let state = INTERCEPT_STATE.load();
        if !state.active || state.mode == InterceptMode::Off {
            return false;
        }
        let norm = normalize_module_name(metadata.target());
        !is_excluded(&norm, &state.exclude)
    }

    fn log(&self, record: &log::Record<'_>) {
        let state = INTERCEPT_STATE.load();
        if !state.active || state.mode == InterceptMode::Off {
            return;
        }
        let target = record.target();
        let norm = normalize_module_name(target);
        if is_excluded(&norm, &state.exclude) {
            return;
        }

        let level = match record.level() {
            log::Level::Error => Level::Error,
            log::Level::Warn => Level::Warning,
            log::Level::Info => Level::Info,
            log::Level::Debug => Level::Debug,
            log::Level::Trace => Level::Trace,
        };

        if !passes_third_party_gate(&norm, level, &state) {
            return;
        }

        let file = record.file().unwrap_or("<unknown>");
        let line = record.line().unwrap_or(0);
        let module = record.module_path().unwrap_or(target);
        let msg = record.args().to_string();

        crate::core::emit_raw_record(
            level,
            target,
            module,
            "<log>",
            file,
            line,
            &msg,
            IndexMap::new(),
            false,
        );
    }

    fn flush(&self) {
        crate::core::flush_sinks_only();
    }
}

/// A `tracing_subscriber::Layer` that forwards `tracing` events into Loggair
/// (used automatically in `Full` mode and composable with host subscribers in `Coexist` mode).
#[derive(Debug, Default, Clone, Copy)]
pub struct LoggairLayer;

#[derive(Default)]
struct EventVisitor {
    message: Option<String>,
    extra: IndexMap<String, Value>,
}

impl Visit for EventVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.extra
                .insert(field.name().to_string(), Value::String(value.to_string()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.extra
            .insert(field.name().to_string(), Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.extra
            .insert(field.name().to_string(), Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.extra
            .insert(field.name().to_string(), Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.extra
            .insert(field.name().to_string(), Value::from(value));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let text = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(text);
        } else {
            self.extra
                .insert(field.name().to_string(), Value::String(text));
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for LoggairLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: LayerContext<'_, S>) {
        let state = INTERCEPT_STATE.load();
        if !state.active || state.mode == InterceptMode::Off {
            return;
        }
        let meta = event.metadata();
        let target = meta.target();
        let norm = normalize_module_name(target);
        if is_excluded(&norm, &state.exclude) {
            return;
        }

        let level = match *meta.level() {
            tracing::Level::ERROR => Level::Error,
            tracing::Level::WARN => Level::Warning,
            tracing::Level::INFO => Level::Info,
            tracing::Level::DEBUG => Level::Debug,
            tracing::Level::TRACE => Level::Trace,
        };

        if !passes_third_party_gate(&norm, level, &state) {
            return;
        }

        let mut visitor = EventVisitor::default();
        event.record(&mut visitor);
        let msg = visitor.message.unwrap_or_default();
        let file = meta.file().unwrap_or("<unknown>");
        let line = meta.line().unwrap_or(0);
        let module = meta.module_path().unwrap_or(target);

        crate::core::emit_raw_record(
            level,
            target,
            module,
            meta.name(),
            file,
            line,
            &msg,
            visitor.extra,
            false,
        );
    }
}

/// Configure `log` and `tracing` interception according to `mode`, `exclude`, and `capture_warnings`.
pub fn setup_interception(
    module_level_prefixes: &[String],
    mode: InterceptMode,
    exclude: &[String],
    capture_warnings: bool,
) {
    if mode == InterceptMode::Off {
        INTERCEPT_STATE.store(Arc::new(InterceptState::default()));
        return;
    }

    let normalized_excludes: Vec<String> =
        exclude.iter().map(|s| normalize_module_name(s)).collect();
    let normalized_prefixes: Vec<String> = module_level_prefixes
        .iter()
        .map(|s| normalize_module_name(s))
        .collect();

    INTERCEPT_STATE.store(Arc::new(InterceptState {
        active: true,
        mode,
        exclude: normalized_excludes,
        module_prefixes: normalized_prefixes,
        capture_warnings,
    }));

    LOG_BRIDGE_INIT.call_once(|| {
        let _ = log::set_boxed_logger(Box::new(StdLogBridge));
    });
    log::set_max_level(log::LevelFilter::Trace);

    if mode == InterceptMode::Full {
        TRACING_GLOBAL_INIT.call_once(|| {
            use tracing_subscriber::layer::SubscriberExt as _;
            let sub = tracing_subscriber::Registry::default().with(LoggairLayer);
            let _ = tracing::subscriber::set_global_default(sub);
        });
    }
}

/// Tear down interception (`reset_logging()`).
pub fn teardown_interception() {
    INTERCEPT_STATE.store(Arc::new(InterceptState::default()));
}

/// Emit a runtime warning (`category: message (file:line)`) when `capture_warnings` is active,
/// or write it to stderr when `capture_warnings` is `false` or `intercept` is `off`.
pub fn emit_warning(category: &str, message: &str, file: &str, line: u32) {
    let state = INTERCEPT_STATE.load();
    let formatted = format!("{category}: {message} ({file}:{line})");
    if state.active && state.capture_warnings {
        crate::core::emit_raw_record(
            Level::Warning,
            "warnings",
            "warnings",
            "warn",
            file,
            line,
            &formatted,
            IndexMap::new(),
            false,
        );
    } else {
        eprintln!("{formatted}");
    }
}
