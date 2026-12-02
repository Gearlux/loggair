//! Distributed rank, process identity, and script-name discovery.
//!
//! Reads the exact launcher environment variables Python `loggair.discovery` reads,
//! in the same priority order (`RANK`, `SLURM_PROCID`, Open MPI, MPICH/Hydra, PMIx,
//! MVAPICH2, then `LOCAL_RANK` topology), caching the hot-path rank in an atomic
//! that [`crate::reset_logging`] clears.

use std::env;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};

/// Direct global-rank environment variables, in decision priority order.
pub const RANK_VARS: &[&str] = &[
    "RANK",
    "SLURM_PROCID",
    "OMPI_COMM_WORLD_RANK",
    "PMI_RANK",
    "PMIX_RANK",
    "MV2_COMM_WORLD_RANK",
];

const RANK_UNCACHED: i64 = -2;
const RANK_NONE: i64 = -1;

static CACHED_RANK: AtomicI64 = AtomicI64::new(RANK_UNCACHED);

fn int_from_env(var: &str) -> Option<u32> {
    let val = env::var(var).ok()?;
    val.trim().parse::<u32>().ok()
}

/// Uncached read of the distributed rank and the environment source that decided it.
///
/// Pure read of the environment — shared between [`get_rank`] and the read-only
/// `loggair` diagnostic CLI.
pub fn detect_rank() -> (Option<u32>, Option<&'static str>) {
    for &var in RANK_VARS {
        if let Some(rank) = int_from_env(var) {
            return (Some(rank), Some(var));
        }
    }

    if let Some(local_rank) = int_from_env("LOCAL_RANK") {
        let node_rank = int_from_env("NODE_RANK")
            .filter(|&n| n > 0)
            .or_else(|| int_from_env("GROUP_RANK"))
            .unwrap_or(0);
        let world_size = match int_from_env("LOCAL_WORLD_SIZE") {
            Some(0) | None => 1,
            Some(w) => w,
        };
        return (
            Some(
                node_rank
                    .saturating_mul(world_size)
                    .saturating_add(local_rank),
            ),
            Some("LOCAL_RANK (+NODE_RANK x LOCAL_WORLD_SIZE)"),
        );
    }

    (None, None)
}

/// Cached distributed rank for the per-record sink filter hot path.
#[inline]
pub fn get_rank() -> Option<u32> {
    let cached = CACHED_RANK.load(Ordering::Relaxed);
    if cached != RANK_UNCACHED {
        return if cached == RANK_NONE {
            None
        } else {
            Some(cached as u32)
        };
    }
    let (rank, _) = detect_rank();
    let encoded = match rank {
        Some(r) => i64::from(r),
        None => RANK_NONE,
    };
    CACHED_RANK.store(encoded, Ordering::Relaxed);
    rank
}

/// Clear the cached rank (called by [`crate::reset_logging`]).
pub(crate) fn clear_rank_cache() {
    CACHED_RANK.store(RANK_UNCACHED, Ordering::Relaxed);
}

/// Logical process name (`"MainProcess"` by default, or `LOGGAIR_PROCESS_NAME` /
/// child worker name when `LOGGAIR_MAIN_PID` indicates a forked/spawned child).
pub fn current_process_name() -> String {
    if let Ok(name) = env::var("LOGGAIR_PROCESS_NAME") {
        if !name.is_empty() {
            return name;
        }
    }
    if let Ok(main_pid_str) = env::var("LOGGAIR_MAIN_PID") {
        if let Ok(main_pid) = main_pid_str.trim().parse::<u32>() {
            let pid = std::process::id();
            if pid != main_pid {
                return format!("Worker-{pid}");
            }
        }
    }
    "MainProcess".to_string()
}

/// Whether the current process is the main process AND rank 0 (or single-process).
pub fn is_main_process() -> bool {
    current_process_name() == "MainProcess" && matches!(get_rank(), None | Some(0))
}

/// Sanitize a worker process name for per-worker filenames (`Worker-1` -> `worker-1`).
pub fn sanitize_worker_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_lowercase());
            prev_dash = ch == '-';
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        format!("pid{}", std::process::id())
    } else {
        trimmed.to_string()
    }
}

/// Determine the base name for the log file (`{script_name}.log`).
///
/// Priority: explicit argument -> `LOGGAIR_SCRIPT_NAME` env var -> `argv[0]` /
/// `current_exe()` stem -> `"app"`.
pub fn determine_script_name(explicit: Option<&str>) -> String {
    if let Some(name) = explicit {
        if !name.is_empty() {
            return name.to_string();
        }
    }

    if let Ok(env_name) = env::var("LOGGAIR_SCRIPT_NAME") {
        if !env_name.is_empty() {
            return env_name;
        }
    }

    if let Some(arg0) = env::args_os().next() {
        let s = arg0.to_string_lossy();
        if !s.is_empty() && !s.starts_with('-') {
            if let Some(stem) = Path::new(s.as_ref()).file_stem() {
                let stem_str = stem.to_string_lossy();
                if !stem_str.is_empty() {
                    return stem_str.into_owned();
                }
            }
        }
    }

    if let Ok(exe) = env::current_exe() {
        if let Some(stem) = exe.file_stem() {
            let stem_str = stem.to_string_lossy();
            if !stem_str.is_empty() {
                return stem_str.into_owned();
            }
        }
    }

    "app".to_string()
}
