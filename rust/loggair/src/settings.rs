//! Loggair's configuration as ONE declaration.
//!
//! [`Settings`] holds the resolved configuration in exact public field order;
//! [`Overrides`] is its typed programmatic override face; [`DOCUMENTED_SETTINGS`]
//! and [`OVERRIDABLE`] expose the metadata table pinned by unit tests against
//! `loggair.example.yaml` and `docs/configuration.md`.
//!
//! Resolution is PURE (`args` > `LOGGAIR_*` env > config files > defaults, by
//! presence rather than truthiness) — no directory is created, no file rotated,
//! no sink added, and no environment variable written.

use std::env;
use std::fmt;
use std::fs;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};

use crate::config::{expand_tilde, json_type_name, load_config};
use crate::discovery;
use crate::error::LoggairError;
use crate::format::CompiledFormat;
use crate::level::Level;
use crate::rotation::{CompressionFormat, RotationPolicy};

/// Default console format (stderr, rank 0 main process only).
pub const DEFAULT_CONSOLE_FORMAT: &str = concat!(
    "<green>{time:YYYY-MM-DD HH:mm:ss}</green> | ",
    "<level>{level: <8}</level> | ",
    "{extra[rank_tag]}<cyan>{name}</cyan>:<cyan>{function}</cyan>:<cyan>{line}</cyan> | ",
    "{extra[context_tag]}<level>{message}</level>"
);

/// Default persistent file format (all ranks/processes, millisecond timestamps).
pub const DEFAULT_FILE_FORMAT: &str = concat!(
    "{time:YYYY-MM-DD HH:mm:ss.SSS} | {level: <8} | ",
    "{extra[rank_tag]}{name}:{function}:{line} | {extra[context_tag]}{message}"
);

/// Closed set of stdlib/`log`/`tracing` interception modes (`Literal["full", "coexist", "off"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InterceptMode {
    Full,
    Coexist,
    Off,
}

impl InterceptMode {
    pub const ALL: [InterceptMode; 3] = [
        InterceptMode::Full,
        InterceptMode::Coexist,
        InterceptMode::Off,
    ];

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            InterceptMode::Full => "full",
            InterceptMode::Coexist => "coexist",
            InterceptMode::Off => "off",
        }
    }

    pub fn parse_setting(raw: &str) -> Result<Self, LoggairError> {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "full" => Ok(InterceptMode::Full),
            "coexist" => Ok(InterceptMode::Coexist),
            "off" => Ok(InterceptMode::Off),
            _ => Err(LoggairError::InvalidValue {
                setting: "intercept".to_string(),
                message: format!(
                    "intercept: invalid value {lower:?}; expected one of [\"coexist\", \"full\", \"off\"]"
                ),
            }),
        }
    }
}

impl fmt::Display for InterceptMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for InterceptMode {
    type Err = LoggairError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_setting(s)
    }
}

impl Serialize for InterceptMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for InterceptMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse_setting(&s).map_err(serde::de::Error::custom)
    }
}

/// Coerce truthy string/bool values (`"true"`, `"1"`, `"t"`, `"y"`, `"yes"`).
pub(crate) fn str_to_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "t" | "y" | "yes"
    )
}

pub(crate) fn value_to_bool(val: &Value) -> bool {
    match val {
        Value::Bool(b) => *b,
        Value::String(s) => str_to_bool(s),
        Value::Number(n) => n.as_i64().map(|i| i != 0).unwrap_or(true),
        Value::Null => false,
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Resolve a POSIX signal name (`"SIGUSR1"`, `"usr2"`, `"SIGHUP"`, or signal int)
/// to its platform signal number, failing fast on unknown or unsupported names.
pub fn resolve_signal_number(raw: &str) -> Result<i32, LoggairError> {
    let trimmed = raw.trim();
    if let Ok(num) = trimmed.parse::<i32>() {
        if num > 0 && num < 64 {
            return Ok(num);
        }
    }
    let mut upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("SIG") {
        upper = format!("SIG{upper}");
    }

    #[cfg(unix)]
    {
        let sig = match upper.as_str() {
            "SIGHUP" => Some(libc::SIGHUP),
            "SIGINT" => Some(libc::SIGINT),
            "SIGQUIT" => Some(libc::SIGQUIT),
            "SIGUSR1" => Some(libc::SIGUSR1),
            "SIGUSR2" => Some(libc::SIGUSR2),
            "SIGTERM" => Some(libc::SIGTERM),
            "SIGCONT" => Some(libc::SIGCONT),
            "SIGWINCH" => Some(libc::SIGWINCH),
            "SIGALRM" => Some(libc::SIGALRM),
            _ => None,
        };
        if let Some(n) = sig {
            return Ok(n);
        }
    }

    Err(LoggairError::InvalidValue {
        setting: "signal".to_string(),
        message: format!(
            "invalid signal {raw:?}; expected a signal name available on this platform, e.g. 'SIGUSR1'"
        ),
    })
}

/// Normalize module names (`::` -> `.`) so `module_levels` rules in `loggair.yaml`
/// match both Python dotted names (`mypkg.io`) and Rust module paths (`mypkg::io`).
#[inline]
pub fn normalize_module_name(name: &str) -> String {
    if name.contains("::") {
        name.replace("::", ".")
    } else {
        name.to_string()
    }
}

/// A parsed `module_levels` rule entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleLevelRule {
    /// Normalized dotted prefix (`mypkg.sub`), sorted longest-first.
    pub prefix: String,
    pub console_no: Option<u8>,
    pub file_no: Option<u8>,
    pub workers_only: bool,
}

/// Raw preserved `module_levels` mapping exposed on [`Settings::module_levels`].
pub type ModuleLevelsMap = IndexMap<String, IndexMap<String, Value>>;

const VALID_RULE_KEYS: [&str; 3] = ["console", "file", "workers_only"];

pub(crate) fn parse_module_levels(
    raw_opt: Option<&Value>,
) -> Result<(ModuleLevelsMap, Vec<ModuleLevelRule>), LoggairError> {
    let Some(raw) = raw_opt else {
        return Ok((IndexMap::new(), Vec::new()));
    };
    if raw.is_null() {
        return Ok((IndexMap::new(), Vec::new()));
    }
    let Some(map) = raw.as_object() else {
        return Err(LoggairError::InvalidValue {
            setting: "module_levels".to_string(),
            message: format!(
                "module_levels: expected a mapping, got {}",
                json_type_name(raw)
            ),
        });
    };

    let mut preserved: IndexMap<String, IndexMap<String, Value>> = IndexMap::new();
    let mut rules = Vec::with_capacity(map.len());

    for (prefix, entry) in map {
        if prefix.is_empty() {
            return Err(LoggairError::InvalidValue {
                setting: "module_levels".to_string(),
                message: format!(
                    "module_levels: prefix keys must be non-empty strings, got {prefix:?}"
                ),
            });
        }
        let Some(entry_obj) = entry.as_object() else {
            return Err(LoggairError::InvalidValue {
                setting: format!("module_levels[{prefix:?}]"),
                message: format!(
                    "module_levels[{prefix:?}]: expected a mapping with keys {VALID_RULE_KEYS:?}, got {}",
                    json_type_name(entry)
                ),
            });
        };

        let mut unknown: Vec<&str> = entry_obj
            .keys()
            .map(String::as_str)
            .filter(|k| !VALID_RULE_KEYS.contains(k))
            .collect();
        unknown.sort_unstable();
        if !unknown.is_empty() {
            return Err(LoggairError::InvalidValue {
                setting: format!("module_levels[{prefix:?}]"),
                message: format!(
                    "module_levels[{prefix:?}]: unknown sub-key(s) {unknown:?}; valid keys are {VALID_RULE_KEYS:?}"
                ),
            });
        }

        let console_val = entry_obj.get("console").filter(|v| !v.is_null());
        let file_val = entry_obj.get("file").filter(|v| !v.is_null());
        if console_val.is_none() && file_val.is_none() {
            return Err(LoggairError::InvalidValue {
                setting: format!("module_levels[{prefix:?}]"),
                message: format!(
                    "module_levels[{prefix:?}]: must set at least one of 'console' or 'file'"
                ),
            });
        }

        let workers_only = match entry_obj.get("workers_only") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                return Err(LoggairError::InvalidValue {
                    setting: format!("module_levels[{prefix:?}].workers_only"),
                    message: format!(
                        "module_levels[{prefix:?}].workers_only: expected bool, got {}",
                        json_type_name(other)
                    ),
                });
            }
        };

        let console_no = match console_val {
            Some(v) => {
                let s = v
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string());
                Some(Level::parse_setting(&s, &format!("module_levels['{prefix}'].console"))?.no())
            }
            None => None,
        };

        let file_no = match file_val {
            Some(v) => {
                let s = v
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string());
                Some(Level::parse_setting(&s, &format!("module_levels['{prefix}'].file"))?.no())
            }
            None => None,
        };

        preserved.insert(
            prefix.clone(),
            entry_obj
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        rules.push(ModuleLevelRule {
            prefix: normalize_module_name(prefix),
            console_no,
            file_no,
            workers_only,
        });
    }

    // Longest prefix first so first-match wins gives the most specific rule.
    rules.sort_by_key(|a| std::cmp::Reverse(a.prefix.len()));
    Ok((preserved, rules))
}

/// Resolve the console `colorize` tri-state (`arg` > non-empty `NO_COLOR` -> `Some(false)` > `None`).
pub fn resolve_colorize(arg: Option<bool>) -> Option<bool> {
    if arg.is_some() {
        return arg;
    }
    if let Ok(nc) = env::var("NO_COLOR") {
        if !nc.is_empty() {
            return Some(false);
        }
    }
    None
}

/// Effective boolean ANSI coloring decision for stderr given `settings.colorize`.
pub fn effective_console_color(colorize: Option<bool>) -> bool {
    match colorize {
        Some(b) => b,
        None => std::io::stderr().is_terminal(),
    }
}

/// Metadata specification of a documented setting (used by drift tests and resolution).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spec {
    pub name: &'static str,
    pub env: Option<&'static str>,
    pub config: bool,
    pub overridable: bool,
    pub secret: bool,
}

/// Every user-settable setting, in declaration order — pinned against
/// `loggair.example.yaml` and `docs/configuration.md`.
pub const DOCUMENTED_SETTINGS: &[Spec] = &[
    Spec {
        name: "log_dir",
        env: Some("LOGGAIR_DIR"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "script_name",
        env: Some("LOGGAIR_SCRIPT_NAME"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "file_level",
        env: Some("LOGGAIR_FILE_LEVEL"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "console_level",
        env: Some("LOGGAIR_CONSOLE_LEVEL"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "module_levels",
        env: None,
        config: true,
        overridable: false,
        secret: false,
    },
    Spec {
        name: "rotation_on_startup",
        env: Some("LOGGAIR_ROTATION_ON_STARTUP"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "retention",
        env: Some("LOGGAIR_RETENTION"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "compression",
        env: Some("LOGGAIR_COMPRESSION"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "rotation",
        env: Some("LOGGAIR_ROTATION"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "enqueue",
        env: Some("LOGGAIR_ENQUEUE"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "colorize",
        env: None,
        config: false,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "serialize",
        env: Some("LOGGAIR_SERIALIZE"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "console_format",
        env: Some("LOGGAIR_CONSOLE_FORMAT"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "file_format",
        env: Some("LOGGAIR_FILE_FORMAT"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "reload_signal",
        env: Some("LOGGAIR_RELOAD_SIGNAL"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "debug_signal",
        env: Some("LOGGAIR_DEBUG_SIGNAL"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "alert_level",
        env: Some("LOGGAIR_ALERT_LEVEL"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "alert_throttle",
        env: Some("LOGGAIR_ALERT_THROTTLE"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "worker_files",
        env: Some("LOGGAIR_WORKER_FILES"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "intercept",
        env: Some("LOGGAIR_INTERCEPT"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "intercept_exclude",
        env: Some("LOGGAIR_INTERCEPT_EXCLUDE"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "capture_warnings",
        env: Some("LOGGAIR_CAPTURE_WARNINGS"),
        config: true,
        overridable: true,
        secret: false,
    },
    Spec {
        name: "alert_urls",
        env: Some("LOGGAIR_ALERT_URLS"),
        config: true,
        overridable: true,
        secret: true,
    },
];

/// Names of the programmatic [`Overrides`] keys, in declaration order.
pub const OVERRIDABLE: &[&str] = &[
    "log_dir",
    "script_name",
    "file_level",
    "console_level",
    "rotation_on_startup",
    "retention",
    "compression",
    "rotation",
    "enqueue",
    "colorize",
    "serialize",
    "console_format",
    "file_format",
    "reload_signal",
    "debug_signal",
    "alert_level",
    "alert_throttle",
    "worker_files",
    "intercept",
    "intercept_exclude",
    "capture_warnings",
    "alert_urls",
];

/// Names of secret settings omitted from [`Settings::to_map`].
pub const SECRET: &[&str] = &["alert_urls"];

/// Typed programmatic overrides accepted by [`crate::configure_logging`],
/// [`crate::reconfigure`], and [`crate::resolve_settings`].
///
/// Every `None` field means "not given" and falls through to `LOGGAIR_*` env vars,
/// config files, and defaults.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Overrides {
    pub log_dir: Option<PathBuf>,
    pub script_name: Option<String>,
    pub file_level: Option<String>,
    pub console_level: Option<String>,
    pub rotation_on_startup: Option<bool>,
    pub retention: Option<usize>,
    pub compression: Option<CompressionFormat>,
    pub rotation: Option<String>,
    pub enqueue: Option<bool>,
    pub colorize: Option<bool>,
    pub serialize: Option<bool>,
    pub console_format: Option<String>,
    pub file_format: Option<String>,
    pub reload_signal: Option<String>,
    pub debug_signal: Option<String>,
    pub alert_level: Option<String>,
    pub alert_throttle: Option<f64>,
    pub worker_files: Option<bool>,
    pub intercept: Option<String>,
    pub intercept_exclude: Option<Vec<String>>,
    pub capture_warnings: Option<bool>,
    pub alert_urls: Option<Vec<String>>,
}

impl Overrides {
    /// Overlay `newer` onto `self`: any `Some(...)` in `newer` wins, while `None`
    /// keeps the previously recorded explicit argument (used by `reconfigure()`).
    pub fn merged_with(&self, newer: &Overrides) -> Overrides {
        Overrides {
            log_dir: newer.log_dir.clone().or_else(|| self.log_dir.clone()),
            script_name: newer
                .script_name
                .clone()
                .or_else(|| self.script_name.clone()),
            file_level: newer.file_level.clone().or_else(|| self.file_level.clone()),
            console_level: newer
                .console_level
                .clone()
                .or_else(|| self.console_level.clone()),
            rotation_on_startup: newer.rotation_on_startup.or(self.rotation_on_startup),
            retention: newer.retention.or(self.retention),
            compression: newer.compression.or(self.compression),
            rotation: newer.rotation.clone().or_else(|| self.rotation.clone()),
            enqueue: newer.enqueue.or(self.enqueue),
            colorize: newer.colorize.or(self.colorize),
            serialize: newer.serialize.or(self.serialize),
            console_format: newer
                .console_format
                .clone()
                .or_else(|| self.console_format.clone()),
            file_format: newer
                .file_format
                .clone()
                .or_else(|| self.file_format.clone()),
            reload_signal: newer
                .reload_signal
                .clone()
                .or_else(|| self.reload_signal.clone()),
            debug_signal: newer
                .debug_signal
                .clone()
                .or_else(|| self.debug_signal.clone()),
            alert_level: newer
                .alert_level
                .clone()
                .or_else(|| self.alert_level.clone()),
            alert_throttle: newer.alert_throttle.or(self.alert_throttle),
            worker_files: newer.worker_files.or(self.worker_files),
            intercept: newer.intercept.clone().or_else(|| self.intercept.clone()),
            intercept_exclude: newer
                .intercept_exclude
                .clone()
                .or_else(|| self.intercept_exclude.clone()),
            capture_warnings: newer.capture_warnings.or(self.capture_warnings),
            alert_urls: newer.alert_urls.clone().or_else(|| self.alert_urls.clone()),
        }
    }

    /// Parse a dynamic key-value mapping into [`Overrides`], rejecting unknown
    /// setting names with [`LoggairError::UnknownSetting`] before any side effect.
    pub fn from_dynamic_map(map: &IndexMap<String, Value>) -> Result<Self, LoggairError> {
        let mut unknown: Vec<String> = map
            .keys()
            .filter(|k| !OVERRIDABLE.contains(&k.as_str()))
            .cloned()
            .collect();
        unknown.sort();
        if !unknown.is_empty() {
            return Err(LoggairError::UnknownSetting {
                unknown,
                valid: OVERRIDABLE,
            });
        }

        let mut out = Overrides::default();
        for (k, v) in map {
            if v.is_null() {
                continue;
            }
            match k.as_str() {
                "log_dir" => out.log_dir = Some(PathBuf::from(value_as_string(v))),
                "script_name" => out.script_name = Some(value_as_string(v)),
                "file_level" => out.file_level = Some(value_as_string(v)),
                "console_level" => out.console_level = Some(value_as_string(v)),
                "rotation_on_startup" => out.rotation_on_startup = Some(value_to_bool(v)),
                "retention" => out.retention = Some(coerce_usize(v, "retention")?),
                "compression" => {
                    out.compression = Some(CompressionFormat::parse_setting(&value_as_string(v))?)
                }
                "rotation" => out.rotation = Some(value_as_string(v)),
                "enqueue" => out.enqueue = Some(value_to_bool(v)),
                "colorize" => out.colorize = Some(value_to_bool(v)),
                "serialize" => out.serialize = Some(value_to_bool(v)),
                "console_format" => out.console_format = Some(value_as_string(v)),
                "file_format" => out.file_format = Some(value_as_string(v)),
                "reload_signal" => out.reload_signal = Some(value_as_string(v)),
                "debug_signal" => out.debug_signal = Some(value_as_string(v)),
                "alert_level" => out.alert_level = Some(value_as_string(v)),
                "alert_throttle" => out.alert_throttle = Some(coerce_f64(v, "alert_throttle")?),
                "worker_files" => out.worker_files = Some(value_to_bool(v)),
                "intercept" => out.intercept = Some(value_as_string(v)),
                "intercept_exclude" => out.intercept_exclude = Some(coerce_csv_list(v)),
                "capture_warnings" => out.capture_warnings = Some(value_to_bool(v)),
                "alert_urls" => out.alert_urls = Some(coerce_csv_list(v)),
                _ => unreachable!(),
            }
        }
        Ok(out)
    }
}

/// Immutable resolved configuration — built exclusively by [`crate::resolve_settings`].
///
/// Fields are private to guarantee immutability (`FrozenInstanceError` analogue);
/// read them via getter methods or [`Settings::to_map`].
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    log_dir: String,
    script_name: String,
    log_file: String,
    file_level: String,
    console_level: String,
    module_levels: IndexMap<String, IndexMap<String, Value>>,
    rotation_on_startup: bool,
    retention: usize,
    compression: Option<CompressionFormat>,
    rotation: Option<String>,
    enqueue: bool,
    colorize: Option<bool>,
    serialize: bool,
    console_format: String,
    file_format: String,
    reload_signal: Option<String>,
    debug_signal: Option<String>,
    alert_level: String,
    alert_throttle: f64,
    worker_files: bool,
    intercept: InterceptMode,
    intercept_exclude: Vec<String>,
    capture_warnings: bool,
    is_main_process: bool,
    rank: Option<u32>,
    alert_urls: Vec<String>,
}

impl Settings {
    pub fn log_dir(&self) -> &str {
        &self.log_dir
    }
    pub fn script_name(&self) -> &str {
        &self.script_name
    }
    pub fn log_file(&self) -> &str {
        &self.log_file
    }
    pub fn file_level(&self) -> &str {
        &self.file_level
    }
    pub fn console_level(&self) -> &str {
        &self.console_level
    }
    pub fn module_levels(&self) -> &IndexMap<String, IndexMap<String, Value>> {
        &self.module_levels
    }
    pub fn rotation_on_startup(&self) -> bool {
        self.rotation_on_startup
    }
    pub fn retention(&self) -> usize {
        self.retention
    }
    pub fn compression(&self) -> Option<CompressionFormat> {
        self.compression
    }
    pub fn rotation(&self) -> Option<&str> {
        self.rotation.as_deref()
    }
    pub fn enqueue(&self) -> bool {
        self.enqueue
    }
    pub fn colorize(&self) -> Option<bool> {
        self.colorize
    }
    pub fn serialize(&self) -> bool {
        self.serialize
    }
    pub fn console_format(&self) -> &str {
        &self.console_format
    }
    pub fn file_format(&self) -> &str {
        &self.file_format
    }
    pub fn reload_signal(&self) -> Option<&str> {
        self.reload_signal.as_deref()
    }
    pub fn debug_signal(&self) -> Option<&str> {
        self.debug_signal.as_deref()
    }
    pub fn alert_level(&self) -> &str {
        &self.alert_level
    }
    pub fn alert_throttle(&self) -> f64 {
        self.alert_throttle
    }
    pub fn worker_files(&self) -> bool {
        self.worker_files
    }
    pub fn intercept(&self) -> InterceptMode {
        self.intercept
    }
    pub fn intercept_exclude(&self) -> &[String] {
        &self.intercept_exclude
    }
    pub fn capture_warnings(&self) -> bool {
        self.capture_warnings
    }
    pub fn is_main_process(&self) -> bool {
        self.is_main_process
    }
    pub fn rank(&self) -> Option<u32> {
        self.rank
    }
    /// Raw alert URLs (reachable in-process, omitted from [`Settings::to_map`] because they carry tokens).
    pub fn alert_urls(&self) -> &[String] {
        &self.alert_urls
    }

    /// Public, JSON-serializable mapping in exact declaration order, omitting secret fields (`alert_urls`).
    pub fn to_map(&self) -> IndexMap<String, Value> {
        let mut m = IndexMap::with_capacity(25);
        m.insert("log_dir".into(), json!(self.log_dir));
        m.insert("script_name".into(), json!(self.script_name));
        m.insert("log_file".into(), json!(self.log_file));
        m.insert("file_level".into(), json!(self.file_level));
        m.insert("console_level".into(), json!(self.console_level));
        m.insert("module_levels".into(), json!(self.module_levels));
        m.insert(
            "rotation_on_startup".into(),
            json!(self.rotation_on_startup),
        );
        m.insert("retention".into(), json!(self.retention));
        m.insert("compression".into(), json!(self.compression));
        m.insert("rotation".into(), json!(self.rotation));
        m.insert("enqueue".into(), json!(self.enqueue));
        m.insert("colorize".into(), json!(self.colorize));
        m.insert("serialize".into(), json!(self.serialize));
        m.insert("console_format".into(), json!(self.console_format));
        m.insert("file_format".into(), json!(self.file_format));
        m.insert("reload_signal".into(), json!(self.reload_signal));
        m.insert("debug_signal".into(), json!(self.debug_signal));
        m.insert("alert_level".into(), json!(self.alert_level));
        m.insert("alert_throttle".into(), json!(self.alert_throttle));
        m.insert("worker_files".into(), json!(self.worker_files));
        m.insert("intercept".into(), json!(self.intercept));
        m.insert("intercept_exclude".into(), json!(self.intercept_exclude));
        m.insert("capture_warnings".into(), json!(self.capture_warnings));
        m.insert("is_main_process".into(), json!(self.is_main_process));
        m.insert("rank".into(), json!(self.rank));
        m
    }
}

/// Internal compiled artifacts needed by `configure_logging` beyond [`Settings`].
#[derive(Debug, Clone)]
pub(crate) struct Compiled {
    pub settings: Settings,
    pub log_dir_path: PathBuf,
    pub log_file_path: PathBuf,
    pub worker_suffix: String,
    pub module_rules: Vec<ModuleLevelRule>,
    pub console_level: Level,
    pub file_level: Level,
    pub alert_level: Level,
    pub console_format: CompiledFormat,
    pub file_format: CompiledFormat,
    pub rotation_policy: Option<RotationPolicy>,
}

fn non_empty_env(var: &str) -> Option<String> {
    match env::var(var) {
        Ok(v) if !v.is_empty() => Some(v),
        _ => None,
    }
}

fn cfg_non_null<'a>(cfg: &'a IndexMap<String, Value>, key: &str) -> Option<&'a Value> {
    cfg.get(key).filter(|v| !v.is_null())
}

fn value_as_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn coerce_usize(v: &Value, name: &str) -> Result<usize, LoggairError> {
    let parsed = match v {
        Value::Number(n) => n.as_u64().map(|u| u as usize),
        Value::String(s) => s.trim().parse::<usize>().ok(),
        _ => None,
    };
    parsed.ok_or_else(|| LoggairError::InvalidValue {
        setting: name.to_string(),
        message: format!("{name}: invalid non-negative integer {v}"),
    })
}

fn coerce_f64(v: &Value, name: &str) -> Result<f64, LoggairError> {
    let parsed = match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    parsed
        .filter(|f| f.is_finite())
        .ok_or_else(|| LoggairError::InvalidValue {
            setting: name.to_string(),
            message: format!("{name}: invalid float {v}"),
        })
}

fn coerce_csv_list(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => s
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect(),
        Value::Array(items) => items
            .iter()
            .filter(|item| !item.is_null())
            .map(value_as_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Resolve a path cleanly to an absolute lexical path without creating directories
/// (`fs::canonicalize` fails when `log_dir` does not exist yet, and `resolve` MUST stay pure).
fn absolutize_pure(path: &Path) -> PathBuf {
    let expanded = expand_tilde(path);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    // If an ancestor exists on disk, canonicalize that prefix so macOS `/var` -> `/private/var`
    // matches Python's `Path.resolve()`, without touching non-existent leaf directories.
    let mut existing = joined.as_path();
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    while !existing.exists() {
        if let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) {
            tail.push(name);
            existing = parent;
        } else {
            break;
        }
    }
    let mut base = fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for part in tail.into_iter().rev() {
        if part == "." {
            continue;
        } else if part == ".." {
            base.pop();
        } else {
            base.push(part);
        }
    }
    base
}

/// Resolve every setting through the full hierarchy — PURELY, with zero side effects.
pub(crate) fn resolve(overrides: &Overrides) -> Result<Compiled, LoggairError> {
    let cfg = load_config();

    // 1. log_dir
    let raw_log_dir: PathBuf = if let Some(ref d) = overrides.log_dir {
        d.clone()
    } else if let Some(e) = non_empty_env("LOGGAIR_DIR") {
        PathBuf::from(e)
    } else if let Some(v) = cfg_non_null(&cfg, "log_dir") {
        PathBuf::from(value_as_string(v))
    } else {
        PathBuf::from("./logs")
    };

    // 2. script_name (raw explicit before fallback discovery)
    let explicit_script: Option<String> = if let Some(ref s) = overrides.script_name {
        Some(s.clone())
    } else if let Some(e) = non_empty_env("LOGGAIR_SCRIPT_NAME") {
        Some(e)
    } else {
        cfg_non_null(&cfg, "script_name").map(value_as_string)
    };

    // 3. file_level
    let raw_file_level = if let Some(ref l) = overrides.file_level {
        l.clone()
    } else if let Some(e) = non_empty_env("LOGGAIR_FILE_LEVEL") {
        e
    } else if let Some(v) = cfg_non_null(&cfg, "file_level") {
        value_as_string(v)
    } else {
        "DEBUG".to_string()
    };
    let file_level = Level::parse_setting(&raw_file_level, "file_level")?;

    // 4. console_level
    let raw_console_level = if let Some(ref l) = overrides.console_level {
        l.clone()
    } else if let Some(e) = non_empty_env("LOGGAIR_CONSOLE_LEVEL") {
        e
    } else if let Some(v) = cfg_non_null(&cfg, "console_level") {
        value_as_string(v)
    } else {
        "INFO".to_string()
    };
    let console_level = Level::parse_setting(&raw_console_level, "console_level")?;

    // 5. rotation_on_startup (presence-based: `false` wins over `true` default!)
    let rotation_on_startup = if let Some(b) = overrides.rotation_on_startup {
        b
    } else if let Some(e) = non_empty_env("LOGGAIR_ROTATION_ON_STARTUP") {
        str_to_bool(&e)
    } else if let Some(v) = cfg_non_null(&cfg, "rotation_on_startup") {
        value_to_bool(v)
    } else {
        true
    };

    // 6. retention (presence-based: `0` wins over `5` default!)
    let retention = if let Some(r) = overrides.retention {
        r
    } else if let Some(e) = non_empty_env("LOGGAIR_RETENTION") {
        coerce_usize(&Value::String(e), "retention")?
    } else if let Some(v) = cfg_non_null(&cfg, "retention") {
        coerce_usize(v, "retention")?
    } else {
        5
    };

    // 7. compression
    let compression = if let Some(c) = overrides.compression {
        Some(c)
    } else if let Some(e) = non_empty_env("LOGGAIR_COMPRESSION") {
        Some(CompressionFormat::parse_setting(&e)?)
    } else if let Some(v) = cfg_non_null(&cfg, "compression") {
        Some(CompressionFormat::parse_setting(&value_as_string(v))?)
    } else {
        None
    };

    // 8. rotation (validated eagerly so invalid specs fail fast at configure/resolve time)
    let rotation = if let Some(ref r) = overrides.rotation {
        Some(r.clone())
    } else if let Some(e) = non_empty_env("LOGGAIR_ROTATION") {
        Some(e)
    } else {
        cfg_non_null(&cfg, "rotation").map(value_as_string)
    };
    let rotation_policy = match rotation {
        Some(ref spec) => Some(RotationPolicy::parse(spec)?),
        None => None,
    };

    // 9. enqueue
    let enqueue = if let Some(b) = overrides.enqueue {
        b
    } else if let Some(e) = non_empty_env("LOGGAIR_ENQUEUE") {
        str_to_bool(&e)
    } else if let Some(v) = cfg_non_null(&cfg, "enqueue") {
        value_to_bool(v)
    } else {
        false
    };

    // 10. serialize
    let serialize = if let Some(b) = overrides.serialize {
        b
    } else if let Some(e) = non_empty_env("LOGGAIR_SERIALIZE") {
        str_to_bool(&e)
    } else if let Some(v) = cfg_non_null(&cfg, "serialize") {
        value_to_bool(v)
    } else {
        false
    };

    // 11. colorize (argument + NO_COLOR only; no YAML key; forced Some(false) under serialize)
    let colorize = if serialize {
        Some(false)
    } else {
        resolve_colorize(overrides.colorize)
    };

    // 12. console_format & file_format (validated eagerly for malformed color markup)
    let console_format_str = if let Some(ref f) = overrides.console_format {
        f.clone()
    } else if let Some(e) = non_empty_env("LOGGAIR_CONSOLE_FORMAT") {
        e
    } else if let Some(v) = cfg_non_null(&cfg, "console_format") {
        value_as_string(v)
    } else {
        DEFAULT_CONSOLE_FORMAT.to_string()
    };
    let console_format = CompiledFormat::compile(&console_format_str, "console_format")?;

    let file_format_str = if let Some(ref f) = overrides.file_format {
        f.clone()
    } else if let Some(e) = non_empty_env("LOGGAIR_FILE_FORMAT") {
        e
    } else if let Some(v) = cfg_non_null(&cfg, "file_format") {
        value_as_string(v)
    } else {
        DEFAULT_FILE_FORMAT.to_string()
    };
    let file_format = CompiledFormat::compile(&file_format_str, "file_format")?;

    // 13. reload_signal & debug_signal (validated eagerly, preserving original spelling)
    let reload_signal = if let Some(ref s) = overrides.reload_signal {
        Some(s.clone())
    } else if let Some(e) = non_empty_env("LOGGAIR_RELOAD_SIGNAL") {
        Some(e)
    } else {
        cfg_non_null(&cfg, "reload_signal").map(value_as_string)
    };
    if let Some(ref sig) = reload_signal {
        resolve_signal_number(sig)?;
    }

    let debug_signal = if let Some(ref s) = overrides.debug_signal {
        Some(s.clone())
    } else if let Some(e) = non_empty_env("LOGGAIR_DEBUG_SIGNAL") {
        Some(e)
    } else {
        cfg_non_null(&cfg, "debug_signal").map(value_as_string)
    };
    if let Some(ref sig) = debug_signal {
        resolve_signal_number(sig)?;
    }

    // 14. alert_level & alert_throttle
    let raw_alert_level = if let Some(ref l) = overrides.alert_level {
        l.clone()
    } else if let Some(e) = non_empty_env("LOGGAIR_ALERT_LEVEL") {
        e
    } else if let Some(v) = cfg_non_null(&cfg, "alert_level") {
        value_as_string(v)
    } else {
        "ERROR".to_string()
    };
    let alert_level = Level::parse_setting(&raw_alert_level, "alert_level")?;

    let alert_throttle = if let Some(t) = overrides.alert_throttle {
        t
    } else if let Some(e) = non_empty_env("LOGGAIR_ALERT_THROTTLE") {
        coerce_f64(&Value::String(e), "alert_throttle")?
    } else if let Some(v) = cfg_non_null(&cfg, "alert_throttle") {
        coerce_f64(v, "alert_throttle")?
    } else {
        60.0
    };

    // 15. worker_files
    let worker_files = if let Some(b) = overrides.worker_files {
        b
    } else if let Some(e) = non_empty_env("LOGGAIR_WORKER_FILES") {
        str_to_bool(&e)
    } else if let Some(v) = cfg_non_null(&cfg, "worker_files") {
        value_to_bool(v)
    } else {
        false
    };

    // 16. intercept, intercept_exclude, capture_warnings
    let raw_intercept = if let Some(ref m) = overrides.intercept {
        m.clone()
    } else if let Some(e) = non_empty_env("LOGGAIR_INTERCEPT") {
        e
    } else if let Some(v) = cfg_non_null(&cfg, "intercept") {
        value_as_string(v)
    } else {
        "full".to_string()
    };
    let intercept = InterceptMode::parse_setting(&raw_intercept)?;

    let intercept_exclude = if let Some(ref list) = overrides.intercept_exclude {
        list.clone()
    } else if let Some(e) = non_empty_env("LOGGAIR_INTERCEPT_EXCLUDE") {
        coerce_csv_list(&Value::String(e))
    } else if let Some(v) = cfg_non_null(&cfg, "intercept_exclude") {
        coerce_csv_list(v)
    } else {
        Vec::new()
    };

    let capture_warnings = if let Some(b) = overrides.capture_warnings {
        b
    } else if let Some(e) = non_empty_env("LOGGAIR_CAPTURE_WARNINGS") {
        str_to_bool(&e)
    } else if let Some(v) = cfg_non_null(&cfg, "capture_warnings") {
        value_to_bool(v)
    } else {
        true
    };

    // 17. alert_urls (secret)
    let alert_urls = if let Some(ref urls) = overrides.alert_urls {
        urls.clone()
    } else if let Some(e) = non_empty_env("LOGGAIR_ALERT_URLS") {
        coerce_csv_list(&Value::String(e))
    } else if let Some(v) = cfg_non_null(&cfg, "alert_urls") {
        coerce_csv_list(v)
    } else {
        Vec::new()
    };

    // 18. Derived values
    let (module_levels_map, module_rules) = parse_module_levels(cfg.get("module_levels"))?;
    let rank = discovery::get_rank();
    let proc_name = discovery::current_process_name();
    let is_main_proc = proc_name == "MainProcess" && matches!(rank, None | Some(0));

    let log_dir_path = absolutize_pure(&raw_log_dir);
    let script_name = discovery::determine_script_name(explicit_script.as_deref());

    let mut suffix_parts: Vec<String> = Vec::new();
    if worker_files && !is_main_proc {
        if let Some(r) = rank {
            if r > 0 {
                suffix_parts.push(format!("rank{r}"));
            }
        }
        if proc_name != "MainProcess" {
            suffix_parts.push(discovery::sanitize_worker_name(&proc_name));
        }
    }
    let worker_suffix = suffix_parts
        .iter()
        .map(|p| format!(".{p}"))
        .collect::<String>();
    let log_file_path = log_dir_path.join(format!("{script_name}{worker_suffix}.log"));

    let settings = Settings {
        log_dir: log_dir_path.to_string_lossy().into_owned(),
        script_name,
        log_file: log_file_path.to_string_lossy().into_owned(),
        file_level: file_level.as_str().to_string(),
        console_level: console_level.as_str().to_string(),
        module_levels: module_levels_map,
        rotation_on_startup,
        retention,
        compression,
        rotation,
        enqueue,
        colorize,
        serialize,
        console_format: console_format_str,
        file_format: file_format_str,
        reload_signal,
        debug_signal,
        alert_level: alert_level.as_str().to_string(),
        alert_throttle,
        worker_files,
        intercept,
        intercept_exclude,
        capture_warnings,
        is_main_process: is_main_proc,
        rank,
        alert_urls,
    };

    Ok(Compiled {
        settings,
        log_dir_path,
        log_file_path,
        worker_suffix,
        module_rules,
        console_level,
        file_level,
        alert_level,
        console_format,
        file_format,
        rotation_policy,
    })
}
