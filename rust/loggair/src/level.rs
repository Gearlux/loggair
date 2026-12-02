//! Log severity levels, including `TRAIL` (severity 7) for call tracing.
//!
//! Loggair uses Loguru's numeric severities plus `TRAIL` at 7 (between `TRACE` at 5
//! and `DEBUG` at 10). `TRAIL` is part of the closed [`Level`] enum from the moment
//! the crate is linked, so `file_level: TRAIL` in `loggair.yaml` always resolves
//! without importing anything extra.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::LoggairError;

/// Severity number of [`Level::Trail`].
pub const TRAIL_NO: u8 = 7;

/// Canonical name of the call-tracing level.
pub const TRAIL: &str = "TRAIL";

/// Returned by [`crate::effective_level_no`] when no record can reach any sink
/// (logging disabled via `LOGGAIR_DISABLE_*` or not yet configured).
pub const NOTHING_REACHABLE: u8 = u8::MAX;

/// Closed set of Loggair severity levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Level {
    Trace = 5,
    Trail = 7,
    Debug = 10,
    Info = 20,
    Success = 25,
    Warning = 30,
    Error = 40,
    Critical = 50,
}

impl Level {
    /// All canonical levels in ascending severity order.
    pub const ALL: [Level; 8] = [
        Level::Trace,
        Level::Trail,
        Level::Debug,
        Level::Info,
        Level::Success,
        Level::Warning,
        Level::Error,
        Level::Critical,
    ];

    /// Numeric severity (`TRACE=5`, `TRAIL=7`, `DEBUG=10`, `INFO=20`, `SUCCESS=25`,
    /// `WARNING=30`, `ERROR=40`, `CRITICAL=50`).
    #[inline]
    pub const fn no(self) -> u8 {
        self as u8
    }

    /// Canonical uppercase level name.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Level::Trace => "TRACE",
            Level::Trail => "TRAIL",
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Success => "SUCCESS",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
            Level::Critical => "CRITICAL",
        }
    }

    /// ANSI SGR escape sequence used by `<level>` markup on colorized consoles.
    #[inline]
    pub const fn ansi_style(self) -> &'static str {
        match self {
            Level::Trace => "\x1b[36;1m",    // bold cyan
            Level::Trail => "\x1b[2m",       // dim
            Level::Debug => "\x1b[34;1m",    // bold blue
            Level::Info => "\x1b[1m",        // bold
            Level::Success => "\x1b[32;1m",  // bold green
            Level::Warning => "\x1b[33;1m",  // bold yellow
            Level::Error => "\x1b[31;1m",    // bold red
            Level::Critical => "\x1b[41;1m", // bold on red background
        }
    }

    /// Parse a level name for configuration setting `where_key`, failing with a
    /// located [`LoggairError::InvalidValue`] naming `where_key` (never a hardcoded prefix).
    pub fn parse_setting(raw: &str, where_key: &str) -> Result<Self, LoggairError> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "TRACE" => Ok(Level::Trace),
            "TRAIL" => Ok(Level::Trail),
            "DEBUG" => Ok(Level::Debug),
            "INFO" => Ok(Level::Info),
            "SUCCESS" => Ok(Level::Success),
            "WARNING" => Ok(Level::Warning),
            "ERROR" => Ok(Level::Error),
            "CRITICAL" => Ok(Level::Critical),
            _ => Err(LoggairError::InvalidValue {
                setting: where_key.to_string(),
                message: format!("invalid level '{raw}' for {where_key}"),
            }),
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Level {
    type Err = LoggairError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_setting(s, "level")
    }
}

impl Serialize for Level {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Level {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse_setting(&s, "level").map_err(serde::de::Error::custom)
    }
}
