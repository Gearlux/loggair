//! # Loggair
//!
//! Modern, multiprocess-safe logging for High-Performance Computing and Machine Learning.
//!
//! One [`get_logger`] + [`info!`] call configures every process of a distributed job:
//! rank 0 prints to `stderr`, the persistent log file records every rank tagged `[rank N]`,
//! each run starts a fresh log file (archiving the previous one), and events from the
//! standard `log` and `tracing` ecosystems land in the same sinks.

pub mod alerts;
pub mod config;
pub mod context;
pub mod core;
pub mod discovery;
pub mod error;
pub mod format;
pub mod intercept;
pub mod level;
pub mod rotation;
pub mod settings;
pub mod signals;
pub mod track;

/// Crate version read from `Cargo.toml` metadata (`CARGO_PKG_VERSION`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub use crate::alerts::{redact_alert_urls, register_alert_scheme, AlertTransport};
pub use crate::context::{clear_context, context, get_context, set_context, ContextGuard};
pub use crate::core::{
    add_sink, configure_logging, configure_logging_ext, configure_logging_map, effective_level_no,
    force_no_color, get_active_config, get_dynamic_logger, get_logger, is_configured, reconfigure,
    remove_sink, reset_logging, resolve_settings, resolve_settings_map, shutdown_logging,
    upgrade_to_enqueue, ApplicationSink, Logger, SinkId,
};
pub use crate::error::LoggairError;
pub use crate::format::Record;
pub use crate::intercept::{emit_warning, LoggairLayer};
pub use crate::level::{Level, NOTHING_REACHABLE, TRAIL, TRAIL_NO};
pub use crate::rotation::{CompressionFormat, RotationPolicy};
pub use crate::settings::{
    InterceptMode, Overrides, Settings, DEFAULT_CONSOLE_FORMAT, DEFAULT_FILE_FORMAT,
    DOCUMENTED_SETTINGS, OVERRIDABLE, SECRET,
};
pub use crate::track::SpyRender;
pub use loggair_macros::{spy, track};

/// Assemble the read-only installation and configuration diagnostic report
/// (shared between `loggair` CLI and programmatic callers).
///
/// Side-effect-free by construction: never creates directories, rotates files,
/// installs sinks, or modifies environment variables.
pub fn collect_diagnostic_report() -> indexmap::IndexMap<String, serde_json::Value> {
    use indexmap::IndexMap;
    use serde_json::json;

    let (rank, rank_source) = discovery::detect_rank();
    let config_files: Vec<serde_json::Value> = config::config_file_candidates()
        .into_iter()
        .map(|p| {
            let expanded = config::expand_tilde(&p);
            json!({
                "path": expanded.to_string_lossy(),
                "found": expanded.is_file(),
            })
        })
        .collect();

    let mut report = IndexMap::new();
    report.insert("loggair".into(), json!(VERSION));
    report.insert(
        "platform".into(),
        json!(format!(
            "{}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )),
    );
    report.insert(
        "process".into(),
        json!({
            "pid": std::process::id(),
            "name": discovery::current_process_name(),
            "rank": rank,
            "rank_source": rank_source,
        }),
    );
    report.insert("config_files".into(), json!(config_files));
    report.insert("merged_file_config".into(), json!(config::load_config()));
    report.insert("configured_in_this_process".into(), json!(is_configured()));

    match resolve_settings(&Overrides::default()) {
        Ok(settings) => {
            let mut resolved = settings.to_map();
            resolved.insert(
                "alert_urls".into(),
                json!(redact_alert_urls(settings.alert_urls())),
            );
            report.insert("resolved".into(), json!(resolved));
        }
        Err(err) => {
            report.insert("resolution_error".into(), json!(err.to_string()));
        }
    }

    report
}

/// Private runtime items invoked by Loggair's declarative and procedural macros.
#[doc(hidden)]
pub mod __private {
    pub use crate::core::{GENERATION, MIN_SINK_FLOOR};
    pub use crate::track::{
        apply_cap, emit_trace_entry, emit_trace_exit, is_trace_enabled, SpyTier1, SpyTier2,
        SpyTier3, SpyWrap, SyncTraceGuard, TraceSite, TracedFuture,
    };

    /// Extract the enclosing function or method name from `type_name_of_val(&__probe)`.
    #[inline]
    pub fn extract_function_name(probe_type_name: &'static str) -> &'static str {
        let stripped = probe_type_name
            .strip_suffix("::__loggair_fn_probe")
            .unwrap_or(probe_type_name);
        let without_closures =
            std::iter::successors(Some(stripped), |s| s.strip_suffix("::{{closure}}"))
                .last()
                .unwrap_or(stripped);
        match without_closures.rsplit_once("::") {
            Some((_, func)) if !func.is_empty() => func,
            _ => without_closures,
        }
    }
}

/// Internal dispatcher used by `trace!`, `trail!`, `debug!`, `info!`, `success!`,
/// `warning!`, `error!`, and `critical!`.
#[doc(hidden)]
#[macro_export]
macro_rules! __loggair_emit {
    ($level:expr, $logger:expr, $($arg:tt)+) => {{
        fn __loggair_fn_probe() {}
        let __fn_name = $crate::__private::extract_function_name(
            ::core::any::type_name_of_val(&__loggair_fn_probe),
        );
        (&$logger).emit_at(
            $level,
            ::core::module_path!(),
            __fn_name,
            ::core::file!(),
            ::core::line!(),
            ::core::format_args!($($arg)+),
        );
    }};
}

/// Emit a record at [`Level::Trace`] (`5`). Accepts either `(logger, "fmt", ...)` or `("fmt", ...)`.
#[macro_export]
macro_rules! trace {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::__loggair_emit!($crate::Level::Trace, $crate::Logger::caller(), $fmt $(, $($arg)*)?)
    };
    ($logger:expr, $($arg:tt)+) => {
        $crate::__loggair_emit!($crate::Level::Trace, $logger, $($arg)+)
    };
}

/// Emit a record at [`Level::Trail`] (`7`, call tracing). Accepts `(logger, "fmt", ...)` or `("fmt", ...)`.
#[macro_export]
macro_rules! trail {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::__loggair_emit!($crate::Level::Trail, $crate::Logger::caller(), $fmt $(, $($arg)*)?)
    };
    ($logger:expr, $($arg:tt)+) => {
        $crate::__loggair_emit!($crate::Level::Trail, $logger, $($arg)+)
    };
}

/// Emit a record at [`Level::Debug`] (`10`). Accepts `(logger, "fmt", ...)` or `("fmt", ...)`.
#[macro_export]
macro_rules! debug {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::__loggair_emit!($crate::Level::Debug, $crate::Logger::caller(), $fmt $(, $($arg)*)?)
    };
    ($logger:expr, $($arg:tt)+) => {
        $crate::__loggair_emit!($crate::Level::Debug, $logger, $($arg)+)
    };
}

/// Emit a record at [`Level::Info`] (`20`). Accepts `(logger, "fmt", ...)` or `("fmt", ...)`.
#[macro_export]
macro_rules! info {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::__loggair_emit!($crate::Level::Info, $crate::Logger::caller(), $fmt $(, $($arg)*)?)
    };
    ($logger:expr, $($arg:tt)+) => {
        $crate::__loggair_emit!($crate::Level::Info, $logger, $($arg)+)
    };
}

/// Emit a record at [`Level::Success`] (`25`). Accepts `(logger, "fmt", ...)` or `("fmt", ...)`.
#[macro_export]
macro_rules! success {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::__loggair_emit!($crate::Level::Success, $crate::Logger::caller(), $fmt $(, $($arg)*)?)
    };
    ($logger:expr, $($arg:tt)+) => {
        $crate::__loggair_emit!($crate::Level::Success, $logger, $($arg)+)
    };
}

/// Emit a record at [`Level::Warning`] (`30`). Accepts `(logger, "fmt", ...)` or `("fmt", ...)`.
#[macro_export]
macro_rules! warning {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::__loggair_emit!($crate::Level::Warning, $crate::Logger::caller(), $fmt $(, $($arg)*)?)
    };
    ($logger:expr, $($arg:tt)+) => {
        $crate::__loggair_emit!($crate::Level::Warning, $logger, $($arg)+)
    };
}

/// Emit a record at [`Level::Error`] (`40`). Accepts `(logger, "fmt", ...)` or `("fmt", ...)`.
#[macro_export]
macro_rules! error {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::__loggair_emit!($crate::Level::Error, $crate::Logger::caller(), $fmt $(, $($arg)*)?)
    };
    ($logger:expr, $($arg:tt)+) => {
        $crate::__loggair_emit!($crate::Level::Error, $logger, $($arg)+)
    };
}

/// Emit a record at [`Level::Critical`] (`50`). Accepts `(logger, "fmt", ...)` or `("fmt", ...)`.
#[macro_export]
macro_rules! critical {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::__loggair_emit!($crate::Level::Critical, $crate::Logger::caller(), $fmt $(, $($arg)*)?)
    };
    ($logger:expr, $($arg:tt)+) => {
        $crate::__loggair_emit!($crate::Level::Critical, $logger, $($arg)+)
    };
}
