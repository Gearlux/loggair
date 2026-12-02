//! Hermetic test isolation guard shared across Rust integration tests.
//!
//! Redirects `HOME`, `XDG_CONFIG_HOME`, and the working directory into a per-test
//! `TempDir`, scrubs all `LOGGAIR_*` / `NO_COLOR` / launcher rank variables, and
//! calls `loggair::reset_logging()` on both entry and `Drop`.

#![allow(dead_code)]

use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use loggair::{ApplicationSink, Record};
use tempfile::TempDir;

static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

const SCRUBBED_VARS: &[&str] = &[
    "LOGGAIR_DIR",
    "LOGGAIR_SCRIPT_NAME",
    "LOGGAIR_FILE_LEVEL",
    "LOGGAIR_CONSOLE_LEVEL",
    "LOGGAIR_ROTATION_ON_STARTUP",
    "LOGGAIR_RETENTION",
    "LOGGAIR_COMPRESSION",
    "LOGGAIR_ROTATION",
    "LOGGAIR_ENQUEUE",
    "LOGGAIR_EAGER_ENQUEUE",
    "LOGGAIR_SERIALIZE",
    "LOGGAIR_CONSOLE_FORMAT",
    "LOGGAIR_FILE_FORMAT",
    "LOGGAIR_RELOAD_SIGNAL",
    "LOGGAIR_DEBUG_SIGNAL",
    "LOGGAIR_ALERT_LEVEL",
    "LOGGAIR_ALERT_THROTTLE",
    "LOGGAIR_ALERT_URLS",
    "LOGGAIR_WORKER_FILES",
    "LOGGAIR_INTERCEPT",
    "LOGGAIR_INTERCEPT_EXCLUDE",
    "LOGGAIR_CAPTURE_WARNINGS",
    "LOGGAIR_DISABLE_LOGGING",
    "LOGGAIR_DISABLE_MULTIPROCESS_LOGGING",
    "LOGGAIR_PROCESS_NAME",
    "LOGGAIR_MAIN_PID",
    "NO_COLOR",
    "XDG_CONFIG_HOME",
    "HOME",
    "RANK",
    "SLURM_PROCID",
    "OMPI_COMM_WORLD_RANK",
    "PMI_RANK",
    "PMIX_RANK",
    "MV2_COMM_WORLD_RANK",
    "LOCAL_RANK",
    "NODE_RANK",
    "GROUP_RANK",
    "LOCAL_WORLD_SIZE",
];

pub struct IsolatedTest {
    _guard: MutexGuard<'static, ()>,
    pub tmp: TempDir,
    saved_cwd: PathBuf,
    saved_env: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl IsolatedTest {
    pub fn new() -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        loggair::reset_logging();
        loggair::track::reset_flow_probe_for_tests();

        let saved_cwd = env::current_dir().expect("valid cwd");
        let saved_env: Vec<_> = SCRUBBED_VARS.iter().map(|&k| (k, env::var_os(k))).collect();
        for &k in SCRUBBED_VARS {
            env::remove_var(k);
        }

        let tmp = TempDir::new().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg = home.join(".config");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&xdg).expect("create xdg");
        std::fs::create_dir_all(&work).expect("create work");

        env::set_var("HOME", &home);
        env::set_var("XDG_CONFIG_HOME", &xdg);
        env::set_current_dir(&work).expect("chdir work");

        Self {
            _guard: guard,
            tmp,
            saved_cwd,
            saved_env,
        }
    }

    pub fn work_dir(&self) -> PathBuf {
        self.tmp.path().join("work")
    }

    pub fn xdg_loggair_dir(&self) -> PathBuf {
        self.tmp.path().join("home").join(".config").join("loggair")
    }

    pub fn write_file(&self, rel: impl AsRef<Path>, content: &str) -> PathBuf {
        let full = self.work_dir().join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir parent");
        }
        std::fs::write(&full, content).expect("write file");
        full
    }
}

impl Drop for IsolatedTest {
    fn drop(&mut self) {
        loggair::reset_logging();
        let _ = env::set_current_dir(&self.saved_cwd);
        for &(k, ref val) in &self.saved_env {
            match val {
                Some(v) => env::set_var(k, v),
                None => env::remove_var(k),
            }
        }
    }
}

/// In-memory capturing sink for deterministic assertions on emitted records.
#[derive(Clone, Default)]
pub struct MemorySink {
    lines: Arc<Mutex<Vec<String>>>,
    min_lvl: u8,
}

impl MemorySink {
    pub fn new(min_lvl: u8) -> Self {
        Self {
            lines: Arc::new(Mutex::new(Vec::new())),
            min_lvl,
        }
    }

    pub fn records(&self) -> Vec<String> {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl ApplicationSink for MemorySink {
    fn min_level(&self) -> u8 {
        self.min_lvl
    }

    fn write(&self, formatted: &str, _record: &Record<'_>) {
        self.lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(formatted.to_string());
    }
}
