//! Startup rotation, runtime size/time rotation, archive compression, and retention purging.
//!
//! Loggair renames `{name}.log` -> `{name}.{YYYY-MM-DD_HH-MM-SS}.log` at startup (main
//! rank/process only on a shared file; every process on its own `worker_files` file),
//! rotates active files at runtime with microsecond timestamps (`_ffffff`), optionally
//! compresses archives to `.gz` or `.zip`, and sweeps timestamped archives per stem
//! while NEVER deleting a bare `{other}.log` that another live process may hold open.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Datelike, Days, Local, NaiveTime, TimeZone, Weekday};
use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zip::write::SimpleFileOptions;
use zip::CompressionMethod;

use crate::discovery;
use crate::error::LoggairError;

/// Closed set of archive compression formats (`Literal["gz", "zip"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompressionFormat {
    Gz,
    Zip,
}

impl CompressionFormat {
    pub const ALL: [CompressionFormat; 2] = [CompressionFormat::Gz, CompressionFormat::Zip];

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            CompressionFormat::Gz => "gz",
            CompressionFormat::Zip => "zip",
        }
    }

    pub fn parse_setting(raw: &str) -> Result<Self, LoggairError> {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "gz" => Ok(CompressionFormat::Gz),
            "zip" => Ok(CompressionFormat::Zip),
            _ => Err(LoggairError::InvalidValue {
                setting: "compression".to_string(),
                message: format!(
                    "compression: invalid value {lower:?}; expected one of [\"gz\", \"zip\"] or None"
                ),
            }),
        }
    }
}

impl fmt::Display for CompressionFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CompressionFormat {
    type Err = LoggairError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_setting(s)
    }
}

impl Serialize for CompressionFormat {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CompressionFormat {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse_setting(&s).map_err(serde::de::Error::custom)
    }
}

/// Regex matching timestamped rotation archives of ANY stem (`{stem}.{ts}.log[.gz|.zip]`),
/// covering both startup (`YYYY-MM-DD_HH-MM-SS`) and runtime (`..._ffffff`) archives,
/// while never matching a bare `{name}.log`.
pub static ARCHIVE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?P<stem>.+)\.\d{4}-\d{2}-\d{2}_\d{2}-\d{2}-\d{2}(?:_\d{6})?\.log(?:\.gz|\.zip)?$",
    )
    .expect("valid archive regex")
});

/// Validated runtime rotation specification (`rotation:` setting).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RotationPolicy {
    /// Roll over when active file size + next record exceeds `max_bytes`.
    SizeBytes(u64),
    /// Roll over after `duration` has elapsed since the current file was opened.
    Interval(Duration),
    /// Roll over daily at `time` (local clock).
    DailyAt(NaiveTime),
    /// Roll over weekly on `weekday` at `time` (local clock).
    WeekdayAt(Weekday, NaiveTime),
}

fn parse_weekday(s: &str) -> Option<Weekday> {
    match s {
        "monday" | "mon" => Some(Weekday::Mon),
        "tuesday" | "tue" | "tues" => Some(Weekday::Tue),
        "wednesday" | "wed" => Some(Weekday::Wed),
        "thursday" | "thu" | "thur" | "thurs" => Some(Weekday::Thu),
        "friday" | "fri" => Some(Weekday::Fri),
        "saturday" | "sat" => Some(Weekday::Sat),
        "sunday" | "sun" => Some(Weekday::Sun),
        _ => None,
    }
}

fn parse_clock_time(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s, "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(s, "%H:%M"))
        .ok()
}

impl RotationPolicy {
    /// Parse a Loguru-compatible rotation specification (`"100 MB"`, `"500 KB"`,
    /// `"daily"`, `"1 week"`, `"00:00"`, `"monday at 12:00"`), failing fast on invalid syntax.
    pub fn parse(spec: &str) -> Result<Self, LoggairError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(LoggairError::InvalidValue {
                setting: "rotation".to_string(),
                message: "rotation: empty rotation specification".to_string(),
            });
        }
        let lower = trimmed.to_ascii_lowercase();

        // 1. Named intervals
        match lower.as_str() {
            "hourly" => return Ok(RotationPolicy::Interval(Duration::from_secs(3600))),
            "daily" => {
                return Ok(RotationPolicy::DailyAt(
                    NaiveTime::from_hms_opt(0, 0, 0).expect("midnight"),
                ))
            }
            "weekly" => return Ok(RotationPolicy::Interval(Duration::from_secs(7 * 86_400))),
            "monthly" => return Ok(RotationPolicy::Interval(Duration::from_secs(30 * 86_400))),
            "yearly" => return Ok(RotationPolicy::Interval(Duration::from_secs(365 * 86_400))),
            _ => {}
        }

        // 2. Clock time ("00:00" or "14:30:00")
        if let Some(t) = parse_clock_time(&lower) {
            return Ok(RotationPolicy::DailyAt(t));
        }

        // 3. Weekday ("monday" or "monday at 12:00")
        if let Some((day_part, time_part)) = lower.split_once(" at ") {
            if let (Some(wd), Some(t)) = (
                parse_weekday(day_part.trim()),
                parse_clock_time(time_part.trim()),
            ) {
                return Ok(RotationPolicy::WeekdayAt(wd, t));
            }
        } else if let Some(wd) = parse_weekday(&lower) {
            return Ok(RotationPolicy::WeekdayAt(
                wd,
                NaiveTime::from_hms_opt(0, 0, 0).expect("midnight"),
            ));
        }

        // 4. "<number> <unit>" (size or duration, with or without space)
        let split_idx = lower
            .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '+' && c != '-')
            .unwrap_or(lower.len());
        if split_idx > 0 && split_idx < lower.len() {
            let num_str = lower[..split_idx].trim();
            let unit_str = lower[split_idx..].trim();
            if let Ok(amount) = num_str.parse::<f64>() {
                if amount.is_finite() && amount > 0.0 {
                    let size_mult: Option<f64> = match unit_str {
                        "b" | "byte" | "bytes" => Some(1.0),
                        "kb" | "kilobyte" | "kilobytes" => Some(1_000.0),
                        "kib" => Some(1_024.0),
                        "mb" | "megabyte" | "megabytes" => Some(1_000_000.0),
                        "mib" => Some(1_048_576.0),
                        "gb" | "gigabyte" | "gigabytes" => Some(1_000_000_000.0),
                        "gib" => Some(1_073_741_824.0),
                        "tb" | "terabyte" | "terabytes" => Some(1_000_000_000_000.0),
                        "tib" => Some(1_099_511_627_776.0),
                        _ => None,
                    };
                    if let Some(mult) = size_mult {
                        let bytes = (amount * mult).round() as u64;
                        if bytes > 0 {
                            return Ok(RotationPolicy::SizeBytes(bytes));
                        }
                    }

                    let dur_secs: Option<f64> = match unit_str {
                        "s" | "sec" | "secs" | "second" | "seconds" => Some(1.0),
                        "m" | "min" | "mins" | "minute" | "minutes" => Some(60.0),
                        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3_600.0),
                        "d" | "day" | "days" => Some(86_400.0),
                        "w" | "week" | "weeks" => Some(7.0 * 86_400.0),
                        _ => None,
                    };
                    if let Some(mult) = dur_secs {
                        let secs = amount * mult;
                        if secs > 0.0 {
                            return Ok(RotationPolicy::Interval(Duration::from_secs_f64(secs)));
                        }
                    }
                }
            }
        }

        Err(LoggairError::InvalidValue {
            setting: "rotation".to_string(),
            message: format!("rotation: cannot parse rotation specification {spec:?}"),
        })
    }

    /// Compute the next scheduled rollover instant from `opened_at` for time-based policies.
    pub fn next_rollover(&self, opened_at: DateTime<Local>) -> Option<DateTime<Local>> {
        match *self {
            RotationPolicy::SizeBytes(_) => None,
            RotationPolicy::Interval(dur) => {
                chrono::Duration::from_std(dur).ok().map(|d| opened_at + d)
            }
            RotationPolicy::DailyAt(target_time) => {
                let today_naive = opened_at.date_naive().and_time(target_time);
                let today_dt = Local
                    .from_local_datetime(&today_naive)
                    .earliest()
                    .unwrap_or(opened_at);
                if today_dt > opened_at {
                    Some(today_dt)
                } else {
                    let next_day = opened_at
                        .date_naive()
                        .checked_add_days(Days::new(1))?
                        .and_time(target_time);
                    Local.from_local_datetime(&next_day).earliest()
                }
            }
            RotationPolicy::WeekdayAt(target_wd, target_time) => {
                let cur_wd = opened_at.weekday().num_days_from_monday();
                let tgt_wd = target_wd.num_days_from_monday();
                let mut days_ahead = (tgt_wd + 7 - cur_wd) % 7;
                if days_ahead == 0 {
                    let candidate_naive = opened_at.date_naive().and_time(target_time);
                    if let Some(candidate) = Local.from_local_datetime(&candidate_naive).earliest()
                    {
                        if candidate > opened_at {
                            return Some(candidate);
                        }
                    }
                    days_ahead = 7;
                }
                let next_date = opened_at
                    .date_naive()
                    .checked_add_days(Days::new(u64::from(days_ahead)))?;
                Local
                    .from_local_datetime(&next_date.and_time(target_time))
                    .earliest()
            }
        }
    }
}

/// Compress `path` into `path.gz` or `path.zip`, removing `path` on success.
///
/// Best-effort: on any error, emits a warning, cleans up any partial archive, and
/// returns the original uncompressed `path` so no rotated log is ever lost.
pub fn compress_file(path: &Path, compression: CompressionFormat) -> PathBuf {
    let file_name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => return path.to_path_buf(),
    };
    let target = path.with_file_name(format!("{file_name}.{}", compression.as_str()));

    let result: io::Result<()> = (|| {
        match compression {
            CompressionFormat::Gz => {
                let mut src = File::open(path)?;
                let dst = File::create(&target)?;
                let mut encoder = GzEncoder::new(dst, Compression::default());
                io::copy(&mut src, &mut encoder)?;
                encoder.finish()?;
            }
            CompressionFormat::Zip => {
                let mut src = File::open(path)?;
                let dst = File::create(&target)?;
                let mut zip = zip::ZipWriter::new(dst);
                let options =
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
                zip.start_file(file_name, options)
                    .map_err(|e| io::Error::other(e.to_string()))?;
                io::copy(&mut src, &mut zip)?;
                let mut finished = zip.finish().map_err(|e| io::Error::other(e.to_string()))?;
                finished.flush()?;
            }
        }
        fs::remove_file(path)?;
        Ok(())
    })();

    match result {
        Ok(()) => target,
        Err(err) => {
            eprintln!("Loggair: Failed to compress {file_name} ({compression}): {err}");
            if target.exists() {
                let _ = fs::remove_file(&target);
            }
            path.to_path_buf()
        }
    }
}

/// Keep the `keep` most recent archives by modification time (tie-broken by name),
/// deleting older ones while silently tolerating concurrent TOCTOU unlinks.
pub fn purge_old_files(candidates: &[PathBuf], keep: usize) {
    let mut dated: Vec<(SystemTime, String, &PathBuf)> = Vec::with_capacity(candidates.len());
    for p in candidates {
        let Ok(meta) = fs::metadata(p) else {
            // Another process sharing the directory already purged this archive.
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        dated.push((mtime, name, p));
    }

    // Newest first.
    dated.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    for (_, _, old) in dated.into_iter().skip(keep) {
        if let Err(err) = fs::remove_file(old) {
            if err.kind() != io::ErrorKind::NotFound {
                eprintln!(
                    "Loggair: Failed to purge old log file {}: {err}",
                    old.display()
                );
            }
        }
    }
}

/// Collect all timestamped archives (`{stem}.{ts}.log[.gz|.zip]`) in `dir` matching `stem`.
pub fn stem_archives(dir: &Path, stem: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(caps) = ARCHIVE_RE.captures(name) {
            if caps.name("stem").map(|m| m.as_str()) == Some(stem) {
                out.push(path);
            }
        }
    }
    out
}

/// Sweep `log_dir` on startup, pruning timestamped archives per stem down to `retention`
/// without ever touching bare `{name}.log` live files.
pub fn sweep_log_dir_archives(log_dir: &Path, retention: usize) {
    let Ok(entries) = fs::read_dir(log_dir) else {
        return;
    };
    let mut by_stem: std::collections::BTreeMap<String, Vec<PathBuf>> =
        std::collections::BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(caps) = ARCHIVE_RE.captures(name) {
            if let Some(stem) = caps.name("stem") {
                by_stem
                    .entry(stem.as_str().to_string())
                    .or_default()
                    .push(path);
            }
        }
    }
    for files in by_stem.values() {
        purge_old_files(files, retention);
    }
}

/// Startup rotation of an existing non-empty `{name}.log` into `{name}.{YYYY-MM-DD_HH-MM-SS}.log`.
pub fn rotate_startup(
    path: &Path,
    retention: usize,
    compression: Option<CompressionFormat>,
    force_owner: bool,
) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if !meta.is_file() || meta.len() == 0 {
        return;
    }
    if !force_owner && !matches!(discovery::get_rank(), None | Some(0)) {
        return;
    }

    let mtime: DateTime<Local> = meta.modified().unwrap_or_else(|_| SystemTime::now()).into();
    let ts = mtime.format("%Y-%m-%d_%H-%M-%S");

    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".to_string());
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let rotated = parent.join(format!("{stem}.{ts}{ext}"));

    if let Err(err) = fs::rename(path, &rotated) {
        eprintln!(
            "Loggair: Failed to rotate log file {}: {err}",
            path.display()
        );
        return;
    }

    if let Some(fmt) = compression {
        compress_file(&rotated, fmt);
    }

    let candidates = stem_archives(parent, &stem);
    purge_old_files(&candidates, retention);
}

/// Runtime rotation of an active log file with microsecond timestamp (`YYYY-MM-DD_HH-MM-SS_ffffff`).
pub fn rotate_runtime(
    path: &Path,
    now: DateTime<Local>,
    retention: usize,
    compression: Option<CompressionFormat>,
) {
    if !path.is_file() {
        return;
    }
    let ts = now.format("%Y-%m-%d_%H-%M-%S_%6f");
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".to_string());
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let rotated = parent.join(format!("{stem}.{ts}{ext}"));

    if let Err(err) = fs::rename(path, &rotated) {
        eprintln!(
            "Loggair: Failed to runtime-rotate log file {}: {err}",
            path.display()
        );
        return;
    }

    if let Some(fmt) = compression {
        compress_file(&rotated, fmt);
    }

    let candidates = stem_archives(parent, &stem);
    purge_old_files(&candidates, retention);
}
