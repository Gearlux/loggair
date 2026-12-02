//! Single-root error hierarchy for `loggair`.
//!
//! Every error returned by `loggair` derives from [`LoggairError`] and names the
//! setting, file, or URL that triggered it so diagnostics point directly at the cause.

use std::path::PathBuf;
use thiserror::Error;

/// Root error type for all `loggair` configuration, validation, and I/O failures.
#[derive(Debug, Error)]
pub enum LoggairError {
    /// An unrecognised setting key was passed to a dynamic override mapping.
    #[error("loggair: unknown setting{} {}; valid settings are {}", if .unknown.len() > 1 { "s" } else { "" }, format_quoted(.unknown), .valid.join(", "))]
    UnknownSetting {
        unknown: Vec<String>,
        valid: &'static [&'static str],
    },

    /// A setting's value failed validation or type coercion.
    #[error("{message}")]
    InvalidValue { setting: String, message: String },

    /// A format string contained malformed or unknown `<color>` markup tags.
    #[error("{setting}: invalid format markup: {message}")]
    InvalidFormat { setting: String, message: String },

    /// An alert destination URL could not be parsed or uses an unsupported scheme.
    #[error("alert_urls: invalid alert URL {url:?} (unknown scheme or unparseable)")]
    AlertUrlInvalid { url: String },

    /// `alert_urls` were configured while the `alerts` Cargo feature was disabled.
    #[error(
        "Loggair alerting (alert_urls) requires the optional 'alerts' feature: \
         enable `loggair = {{ version = \"...\", features = [\"alerts\"] }}`"
    )]
    AlertsFeatureDisabled,

    /// Filesystem I/O failure while creating `log_dir` or opening a log sink.
    #[error("loggair: I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

fn format_quoted(items: &[String]) -> String {
    items
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ")
}
