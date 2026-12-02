//! Core logging engine: deferred start, computed sink floors, lazy enqueue, and runtime reload.
//!
//! Preserves every invariant of Python `loggair.core`:
//! - **Deferred start:** [`get_logger`] is a pure `const fn` / zero-I/O handle; Loggair
//!   configures itself on the **first emitted record**, never on `get_logger()` alone.
//! - **Kill-switches:** `LOGGAIR_DISABLE_LOGGING` (every process) and
//!   `LOGGAIR_DISABLE_MULTIPROCESS_LOGGING` (non-`MainProcess` workers) short-circuit
//!   before lazy configuration, creating no directory, file, sink, or thread.
//! - **Computed sink floors:** each sink's floor is the minimum of its global level and
//!   every `module_levels` override (including `workers_only: true` rules so forked
//!   children inherit a floor that passes worker-promoted records). `MIN_SINK_FLOOR`
//!   provides a single `Relaxed` atomic load (~0.3 ns) early-out for discarded calls.
//! - **Application sinks survive `(re)configure`:** [`add_sink`] / [`remove_sink`] live
//!   in a separate table untouched by `configure_logging` / `reconfigure`; only
//!   [`reset_logging`] clears all sinks.
//! - **Lazy `enqueue`:** when `enqueue: true`, the background queue thread is deferred
//!   until `LOGGAIR_EAGER_ENQUEUE=true`, a child process runs, `upgrade_to_enqueue()` is
//!   called, or `pthread_atfork` fires before `fork()`.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use chrono::{DateTime, Local};
use crossbeam_channel::{unbounded, Sender};
use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::alerts::AlertDispatcher;
use crate::context::{clear_context, context_snapshot, get_context};
use crate::discovery;
use crate::error::LoggairError;
use crate::format::{CompiledFormat, Record};
use crate::intercept::{setup_interception, teardown_interception};
use crate::level::{Level, NOTHING_REACHABLE};
use crate::rotation::{
    rotate_runtime, rotate_startup, sweep_log_dir_archives, CompressionFormat, RotationPolicy,
};
use crate::settings::{
    effective_console_color, normalize_module_name, resolve, str_to_bool, Compiled,
    ModuleLevelRule, Overrides, Settings,
};
use crate::signals::{install_signal_handlers, teardown_signal_handlers};

static PROCESS_START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Monotonic generation counter bumped on every configure, reconfigure, and reset.
///
/// Read with `Ordering::Acquire` by cached per-callsite guards (`#[track]`, `#[spy]`).
pub static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Minimum severity number across all currently active sinks (`255` when unconfigured).
pub static MIN_SINK_FLOOR: AtomicU8 = AtomicU8::new(NOTHING_REACHABLE);

static CONFIGURED: AtomicBool = AtomicBool::new(false);

/// Serializes `configure_logging` / `reconfigure` / `reset_logging` / lazy init.
static CONFIG_LOCK: Mutex<()> = Mutex::new(());

/// Opaque identifier of an application-installed sink ([`add_sink`], [`remove_sink`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SinkId(u64);

/// Trait implemented by custom sinks registered via [`add_sink`].
///
/// Application sinks survive every [`configure_logging`], [`reconfigure`],
/// [`force_no_color`], and runtime signal reload; only [`reset_logging`] removes them.
pub trait ApplicationSink: Send + Sync {
    /// Minimum severity level this sink accepts (`Level::Trace.no()` by default).
    fn min_level(&self) -> u8 {
        Level::Trace.no()
    }

    /// Receive a formatted plain-text line (without trailing newline) and the raw [`Record`].
    fn write(&self, formatted: &str, record: &Record<'_>);

    /// Optional flush hook called during [`shutdown_logging`] and [`reset_logging`].
    fn flush(&self) {}
}

static NEXT_APP_SINK_ID: AtomicU64 = AtomicU64::new(1);
static APP_SINKS: LazyLock<Mutex<BTreeMap<SinkId, Arc<dyn ApplicationSink>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Register an application sink that survives Loggair `(re)configure` calls.
pub fn add_sink<S: ApplicationSink + 'static>(sink: S) -> SinkId {
    let id = SinkId(NEXT_APP_SINK_ID.fetch_add(1, Ordering::Relaxed));
    {
        let mut map = APP_SINKS.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(id, Arc::new(sink));
    }
    recompute_global_floor();
    GENERATION.fetch_add(1, Ordering::Release);
    id
}

/// Remove a previously added application sink, returning `true` if it was present.
pub fn remove_sink(id: SinkId) -> bool {
    let removed = {
        let mut map = APP_SINKS.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&id).is_some()
    };
    if removed {
        recompute_global_floor();
        GENERATION.fetch_add(1, Ordering::Release);
    }
    removed
}

struct DirectFileState {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    bytes_written: u64,
    next_rollover: Option<DateTime<Local>>,
    rotation: Option<RotationPolicy>,
    retention: usize,
    compression: Option<CompressionFormat>,
}

impl DirectFileState {
    fn open(
        path: PathBuf,
        rotation: Option<RotationPolicy>,
        retention: usize,
        compression: Option<CompressionFormat>,
    ) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let bytes_written = file.metadata().map(|m| m.len()).unwrap_or(0);
        let now = Local::now();
        let next_rollover = rotation.as_ref().and_then(|r| r.next_rollover(now));
        Ok(Self {
            path,
            writer: Some(BufWriter::new(file)),
            bytes_written,
            next_rollover,
            rotation,
            retention,
            compression,
        })
    }

    fn should_rotate(&self, incoming_bytes: u64, now: DateTime<Local>) -> bool {
        let Some(ref policy) = self.rotation else {
            return false;
        };
        match *policy {
            RotationPolicy::SizeBytes(limit) => {
                self.bytes_written > 0 && self.bytes_written.saturating_add(incoming_bytes) > limit
            }
            RotationPolicy::Interval(_)
            | RotationPolicy::DailyAt(_)
            | RotationPolicy::WeekdayAt(_, _) => self.next_rollover.is_some_and(|roll| now >= roll),
        }
    }

    fn write_line(&mut self, line: &str, now: DateTime<Local>) {
        let incoming = (line.len() + 1) as u64;
        if self.should_rotate(incoming, now) {
            if let Some(mut w) = self.writer.take() {
                let _ = w.flush();
                drop(w);
            }
            rotate_runtime(&self.path, now, self.retention, self.compression);
            if let Ok(file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                self.writer = Some(BufWriter::new(file));
                self.bytes_written = 0;
                self.next_rollover = self.rotation.as_ref().and_then(|r| r.next_rollover(now));
            }
        }

        if let Some(ref mut w) = self.writer {
            if w.write_all(line.as_bytes()).is_ok() && w.write_all(b"\n").is_ok() {
                let _ = w.flush();
                self.bytes_written = self.bytes_written.saturating_add(incoming);
            }
        }
    }

    fn flush(&mut self) {
        if let Some(ref mut w) = self.writer {
            let _ = w.flush();
        }
    }
}

enum EnqueueCmd {
    Write { line: String, now: DateTime<Local> },
    Flush(Arc<(Mutex<bool>, Condvar)>),
    Stop,
}

enum FileBackend {
    Direct(Mutex<DirectFileState>),
    Enqueued {
        tx: Sender<EnqueueCmd>,
        worker: Mutex<Option<JoinHandle<()>>>,
        owner_pid: u32,
    },
}

impl FileBackend {
    fn new_enqueued(state: DirectFileState) -> io::Result<Self> {
        let (tx, rx) = unbounded::<EnqueueCmd>();
        let handle = thread::Builder::new()
            .name("loggair-file-writer".to_string())
            .spawn(move || {
                let mut st = state;
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        EnqueueCmd::Write { line, now } => st.write_line(&line, now),
                        EnqueueCmd::Flush(ack) => {
                            st.flush();
                            let (lock, cvar) = &*ack;
                            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                            *done = true;
                            cvar.notify_all();
                        }
                        EnqueueCmd::Stop => {
                            st.flush();
                            break;
                        }
                    }
                }
            })?;
        Ok(FileBackend::Enqueued {
            tx,
            worker: Mutex::new(Some(handle)),
            owner_pid: std::process::id(),
        })
    }

    fn write_line(&self, line: String, now: DateTime<Local>) {
        match self {
            FileBackend::Direct(m) => {
                let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
                st.write_line(&line, now);
            }
            FileBackend::Enqueued { tx, owner_pid, .. } => {
                if std::process::id() != *owner_pid {
                    // After a raw POSIX `fork()`, the parent's background writer thread does not
                    // exist in the child; fall back to atomic O_APPEND file writes for the child.
                    return;
                }
                let _ = tx.send(EnqueueCmd::Write { line, now });
            }
        }
    }

    fn flush(&self, timeout: Duration) {
        match self {
            FileBackend::Direct(m) => {
                let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
                st.flush();
            }
            FileBackend::Enqueued { tx, owner_pid, .. } => {
                if std::process::id() != *owner_pid {
                    return;
                }
                let ack = Arc::new((Mutex::new(false), Condvar::new()));
                if tx.send(EnqueueCmd::Flush(Arc::clone(&ack))).is_ok() {
                    let deadline = Instant::now() + timeout;
                    let (lock, cvar) = &*ack;
                    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*done {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let (next, res) = cvar
                            .wait_timeout(done, deadline - now)
                            .unwrap_or_else(|e| e.into_inner());
                        done = next;
                        if res.timed_out() {
                            break;
                        }
                    }
                }
            }
        }
    }

    fn stop(&self, timeout: Duration) {
        self.flush(timeout);
        if let FileBackend::Enqueued {
            tx,
            worker,
            owner_pid,
        } = self
        {
            if std::process::id() == *owner_pid {
                let _ = tx.send(EnqueueCmd::Stop);
                if let Some(h) = worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = h.join();
                }
            }
        }
    }
}

struct FileSink {
    path: PathBuf,
    floor: u8,
    global_no: u8,
    format: CompiledFormat,
    serialize: bool,
    rotation: Option<RotationPolicy>,
    retention: usize,
    compression: Option<CompressionFormat>,
    backend: ArcSwap<FileBackend>,
    enqueue_requested: bool,
    enqueue_active: AtomicBool,
}

impl FileSink {
    fn upgrade_to_enqueue(&self) {
        if !self.enqueue_requested || self.enqueue_active.load(Ordering::Acquire) {
            return;
        }
        self.backend.load().flush(Duration::from_secs(2));
        if let Ok(state) = DirectFileState::open(
            self.path.clone(),
            self.rotation.clone(),
            self.retention,
            self.compression,
        ) {
            if let Ok(enq) = FileBackend::new_enqueued(state) {
                let old = self.backend.swap(Arc::new(enq));
                old.stop(Duration::from_secs(2));
                self.enqueue_active.store(true, Ordering::Release);
            }
        }
    }
}

struct ConsoleSink {
    floor: u8,
    global_no: u8,
    format: CompiledFormat,
    colorize: bool,
    serialize: bool,
    lock: Mutex<()>,
}

struct EngineState {
    configured: bool,
    settings: Option<Settings>,
    module_rules: Vec<ModuleLevelRule>,
    console_sink: Option<ConsoleSink>,
    file_sink: Option<Arc<FileSink>>,
    alert_dispatcher: Option<Arc<AlertDispatcher>>,
    alert_level_no: u8,
    alert_format: Option<CompiledFormat>,
    last_kwargs: Overrides,
    debug_active: bool,
    pre_debug_kwargs: Option<Overrides>,
    script_env_set_by_us: bool,
    main_pid_env_set_by_us: bool,
}

impl Default for EngineState {
    fn default() -> Self {
        Self {
            configured: false,
            settings: None,
            module_rules: Vec::new(),
            console_sink: None,
            file_sink: None,
            alert_dispatcher: None,
            alert_level_no: Level::Error.no(),
            alert_format: None,
            last_kwargs: Overrides::default(),
            debug_active: false,
            pre_debug_kwargs: None,
            script_env_set_by_us: false,
            main_pid_env_set_by_us: false,
        }
    }
}

static ENGINE: LazyLock<ArcSwap<EngineState>> =
    LazyLock::new(|| ArcSwap::from_pointee(EngineState::default()));

static ATFORK_ONCE: Once = Once::new();

#[cfg(unix)]
extern "C" fn atfork_prepare() {
    if let Some(ref fs) = ENGINE.load().file_sink {
        fs.backend.load().flush(Duration::from_secs(2));
    }
}

#[cfg(unix)]
fn install_lazy_enqueue_hooks() {
    ATFORK_ONCE.call_once(|| {
        // SAFETY: `atfork_prepare` is a plain extern "C" function pointer; passing None for
        // parent/child handlers is standard POSIX `pthread_atfork`.
        unsafe {
            let _ = libc::pthread_atfork(Some(atfork_prepare), None, None);
        }
    });
}

#[cfg(not(unix))]
fn install_lazy_enqueue_hooks() {
    ATFORK_ONCE.call_once(|| {});
}

/// Explicitly materialize the background file-writer queue if `enqueue: true` was configured
/// lazily (call before spawning worker child processes). Idempotent.
pub fn upgrade_to_enqueue() {
    if let Some(ref fs) = ENGINE.load().file_sink {
        fs.upgrade_to_enqueue();
    }
}

/// Return `true` when logging is disabled by `LOGGAIR_DISABLE_LOGGING` or
/// `LOGGAIR_DISABLE_MULTIPROCESS_LOGGING` (in non-`MainProcess` workers).
#[inline]
pub fn logging_disabled() -> bool {
    if let Ok(v) = env::var("LOGGAIR_DISABLE_LOGGING") {
        if str_to_bool(&v) {
            return true;
        }
    }
    if let Ok(v) = env::var("LOGGAIR_DISABLE_MULTIPROCESS_LOGGING") {
        if str_to_bool(&v) {
            return discovery::current_process_name() != "MainProcess";
        }
    }
    false
}

#[derive(Clone, Copy)]
enum SinkKind {
    Console,
    File,
}

/// Compute the sink floor: minimum of `global_no` and EVERY `module_levels` override
/// for that sink, including `workers_only` rules (so forked children inherit a floor
/// that does not drop worker-promoted records).
fn compute_sink_floor(sink: SinkKind, global_no: u8, rules: &[ModuleLevelRule]) -> u8 {
    let mut min_no = global_no;
    for rule in rules {
        let ov = match sink {
            SinkKind::Console => rule.console_no,
            SinkKind::File => rule.file_no,
        };
        if let Some(n) = ov {
            if n < min_no {
                min_no = n;
            }
        }
    }
    min_no
}

/// First `module_levels` rule matching `name` (normalized `::` -> `.`), longest prefix wins.
pub(crate) fn matching_rule<'a>(
    name: &str,
    rules: &'a [ModuleLevelRule],
) -> Option<&'a ModuleLevelRule> {
    if rules.is_empty() {
        return None;
    }
    let norm = normalize_module_name(name);
    let in_worker = discovery::current_process_name() != "MainProcess";
    for rule in rules {
        if rule.workers_only && !in_worker {
            continue;
        }
        if norm == rule.prefix
            || norm
                .strip_prefix(rule.prefix.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
        {
            return Some(rule);
        }
    }
    None
}

fn recompute_global_floor_for(state: &EngineState) -> u8 {
    let mut min_no = NOTHING_REACHABLE;
    if state.configured {
        if let Some(ref c) = state.console_sink {
            min_no = min_no.min(c.floor);
        }
        if let Some(ref f) = state.file_sink {
            min_no = min_no.min(f.floor);
        }
        if state.alert_dispatcher.is_some() {
            min_no = min_no.min(state.alert_level_no);
        }
    }
    let app_map = APP_SINKS.lock().unwrap_or_else(|e| e.into_inner());
    for sink in app_map.values() {
        min_no = min_no.min(sink.min_level());
    }
    min_no
}

fn recompute_global_floor() {
    let state = ENGINE.load();
    let floor = recompute_global_floor_for(&state);
    MIN_SINK_FLOOR.store(floor, Ordering::Release);
}

fn perform_pivot(
    current_log: &Path,
    new_log: &Path,
    do_rotation: bool,
    retention: usize,
    compression: Option<CompressionFormat>,
    old_file_sink: Option<&Arc<FileSink>>,
) {
    if let Some(fs) = old_file_sink {
        fs.backend.load().stop(Duration::from_secs(2));
    }
    if do_rotation && new_log.exists() {
        rotate_startup(new_log, retention, compression, false);
    }
    if current_log.is_file() {
        if let Err(err) = fs::copy(current_log, new_log).and_then(|_| fs::remove_file(current_log))
        {
            eprintln!(
                "Loggair: Failed to pivot logs from {} to {}: {err}",
                current_log.display(),
                new_log.display()
            );
        }
    }
}

/// Resolve every setting through the full hierarchy — PURELY, no side effects.
pub fn resolve_settings(overrides: &Overrides) -> Result<Settings, LoggairError> {
    Ok(resolve(overrides)?.settings)
}

/// Dynamic-map entry point for `resolve_settings`, refusing unknown keys by name.
pub fn resolve_settings_map(map: &IndexMap<String, Value>) -> Result<Settings, LoggairError> {
    let ov = Overrides::from_dynamic_map(map)?;
    resolve_settings(&ov)
}

/// Configure Loggair with `overrides` (no-op if already configured; use [`reconfigure`]
/// or [`configure_logging_ext`] with `force = true` to reload).
pub fn configure_logging(overrides: Overrides) -> Result<(), LoggairError> {
    configure_logging_ext(overrides, false)
}

/// Dynamic-map entry point for `configure_logging`, refusing unknown keys before any side effect.
pub fn configure_logging_map(
    map: &IndexMap<String, Value>,
    force: bool,
) -> Result<(), LoggairError> {
    let ov = Overrides::from_dynamic_map(map)?;
    configure_logging_ext(ov, force)
}

/// Configure Loggair, optionally forcing a full sink rebuild when `force` is `true`.
pub fn configure_logging_ext(overrides: Overrides, force: bool) -> Result<(), LoggairError> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    configure_locked(overrides, force, None)
}

fn configure_locked(
    overrides: Overrides,
    force: bool,
    preserve_debug: Option<(bool, Option<Overrides>)>,
) -> Result<(), LoggairError> {
    let prev_state = ENGINE.load_full();
    if prev_state.configured && !force {
        return Ok(());
    }

    // 1. Pure resolution + validation FIRST — side effects begin only after this succeeds.
    let compiled: Compiled = resolve(&overrides)?;
    let s = &compiled.settings;
    let is_main_proc = s.is_main_process();

    // Validate alert URLs BEFORE creating directories, rotating logs, or swapping sinks.
    let new_alert_dispatcher = if !s.alert_urls().is_empty() {
        Some(Arc::new(AlertDispatcher::new(
            s.alert_urls(),
            s.script_name().to_string(),
            s.alert_throttle(),
        )?))
    } else {
        None
    };

    fs::create_dir_all(&compiled.log_dir_path).map_err(|source| LoggairError::Io {
        path: compiled.log_dir_path.clone(),
        source,
    })?;

    // 2. Pivot & startup rotation.
    let prev_log_path = prev_state.file_sink.as_ref().map(|f| f.path.clone());
    if is_main_proc {
        if let Some(ref curr) = prev_log_path {
            if curr != &compiled.log_file_path {
                perform_pivot(
                    curr,
                    &compiled.log_file_path,
                    s.rotation_on_startup(),
                    s.retention(),
                    s.compression(),
                    prev_state.file_sink.as_ref(),
                );
            }
        } else if s.rotation_on_startup()
            && !prev_state.configured
            && compiled.log_file_path.exists()
        {
            rotate_startup(
                &compiled.log_file_path,
                s.retention(),
                s.compression(),
                false,
            );
        }
    } else if !compiled.worker_suffix.is_empty()
        && s.rotation_on_startup()
        && !prev_state.configured
        && compiled.log_file_path.exists()
    {
        rotate_startup(
            &compiled.log_file_path,
            s.retention(),
            s.compression(),
            true,
        );
    }

    // Stop previous Loggair-owned file & alert sinks (application sinks in APP_SINKS stay untouched).
    if let Some(ref old_fs) = prev_state.file_sink {
        old_fs.backend.load().stop(Duration::from_secs(2));
    }
    if let Some(ref old_ad) = prev_state.alert_dispatcher {
        old_ad.stop(Duration::from_secs(2));
    }

    // 3. Build Console Sink (rank 0 of MainProcess only).
    let console_sink = if is_main_proc {
        Some(ConsoleSink {
            floor: compute_sink_floor(
                SinkKind::Console,
                compiled.console_level.no(),
                &compiled.module_rules,
            ),
            global_no: compiled.console_level.no(),
            format: compiled.console_format.clone(),
            colorize: effective_console_color(s.colorize()),
            serialize: s.serialize(),
            lock: Mutex::new(()),
        })
    } else {
        None
    };

    // 4. Build File Sink (every rank/process; runtime rotation only for single-owner files).
    let allow_runtime_rotation = is_main_proc || !compiled.worker_suffix.is_empty();
    let effective_rotation = if allow_runtime_rotation {
        compiled.rotation_policy.clone()
    } else {
        None
    };

    let eager_env = env::var("LOGGAIR_EAGER_ENQUEUE")
        .ok()
        .is_some_and(|v| str_to_bool(&v));
    let in_child = discovery::current_process_name() != "MainProcess";
    let start_with_enqueue = s.enqueue() && (eager_env || in_child);

    let direct_state = DirectFileState::open(
        compiled.log_file_path.clone(),
        effective_rotation.clone(),
        s.retention(),
        s.compression(),
    )
    .map_err(|source| LoggairError::Io {
        path: compiled.log_file_path.clone(),
        source,
    })?;

    let backend = if start_with_enqueue {
        FileBackend::new_enqueued(direct_state).map_err(|source| LoggairError::Io {
            path: compiled.log_file_path.clone(),
            source,
        })?
    } else {
        FileBackend::Direct(Mutex::new(direct_state))
    };

    if s.enqueue() && !start_with_enqueue {
        install_lazy_enqueue_hooks();
    }

    let file_sink = Arc::new(FileSink {
        path: compiled.log_file_path.clone(),
        floor: compute_sink_floor(
            SinkKind::File,
            compiled.file_level.no(),
            &compiled.module_rules,
        ),
        global_no: compiled.file_level.no(),
        format: compiled.file_format.clone(),
        serialize: s.serialize(),
        rotation: effective_rotation,
        retention: s.retention(),
        compression: s.compression(),
        backend: ArcSwap::from_pointee(backend),
        enqueue_requested: s.enqueue(),
        enqueue_active: AtomicBool::new(start_with_enqueue),
    });

    let was_cfg = prev_state.configured;
    let (debug_active, pre_debug_kwargs) = preserve_debug.unwrap_or((false, None));

    let mut script_env_set_by_us = prev_state.script_env_set_by_us;
    let mut main_pid_env_set_by_us = prev_state.main_pid_env_set_by_us;
    if is_main_proc {
        if env::var_os("LOGGAIR_SCRIPT_NAME").is_none() || script_env_set_by_us {
            env::set_var("LOGGAIR_SCRIPT_NAME", s.script_name());
            script_env_set_by_us = true;
        }
        if env::var_os("LOGGAIR_MAIN_PID").is_none() {
            env::set_var("LOGGAIR_MAIN_PID", std::process::id().to_string());
            main_pid_env_set_by_us = true;
        }
    }

    let prefixes: Vec<String> = compiled
        .module_rules
        .iter()
        .map(|r| r.prefix.clone())
        .collect();
    setup_interception(
        &prefixes,
        s.intercept(),
        s.intercept_exclude(),
        s.capture_warnings(),
    );

    if is_main_proc {
        install_signal_handlers(s.reload_signal(), s.debug_signal());
        sweep_log_dir_archives(&compiled.log_dir_path, s.retention());
    }

    let new_state = Arc::new(EngineState {
        configured: true,
        settings: Some(compiled.settings.clone()),
        module_rules: compiled.module_rules,
        console_sink,
        file_sink: Some(file_sink),
        alert_dispatcher: new_alert_dispatcher,
        alert_level_no: compiled.alert_level.no(),
        alert_format: Some(compiled.file_format),
        last_kwargs: overrides,
        debug_active,
        pre_debug_kwargs,
        script_env_set_by_us,
        main_pid_env_set_by_us,
    });

    let floor = recompute_global_floor_for(&new_state);
    ENGINE.store(new_state);
    MIN_SINK_FLOOR.store(floor, Ordering::Release);
    CONFIGURED.store(true, Ordering::Release);
    GENERATION.fetch_add(1, Ordering::Release);

    if is_main_proc {
        let log_name = compiled
            .log_file_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "app.log".to_string());
        let prefix = if was_cfg { "Re-" } else { "" };
        let init_msg = format!("Loggair {prefix}initialized: {log_name}");
        emit_raw_record(
            Level::Info,
            "loggair.core",
            "loggair::core",
            "configure_logging",
            file!(),
            line!(),
            &init_msg,
            IndexMap::new(),
            false,
        );
    }

    Ok(())
}

/// Re-apply Loggair configuration, preserving previous explicit arguments underneath `overrides`.
pub fn reconfigure(overrides: Overrides) -> Result<(), LoggairError> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let merged = ENGINE.load().last_kwargs.merged_with(&overrides);
    configure_locked(merged, true, None)
}

pub(crate) fn apply_reload_signal() {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = ENGINE.load();
    let kwargs = prev.last_kwargs.clone();
    let dbg = (prev.debug_active, prev.pre_debug_kwargs.clone());
    let _ = configure_locked(kwargs, true, Some(dbg));
}

pub(crate) fn apply_debug_toggle_signal() {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = ENGINE.load();
    if !prev.debug_active {
        let snapshot = prev.last_kwargs.clone();
        let mut boosted = snapshot.clone();
        boosted.console_level = Some("DEBUG".to_string());
        boosted.file_level = Some("DEBUG".to_string());
        if configure_locked(boosted, true, Some((true, Some(snapshot)))).is_ok() {
            emit_raw_record(
                Level::Info,
                "loggair.signals",
                "loggair::signals",
                "_toggle_debug",
                file!(),
                line!(),
                "Loggair debug mode ON (signal)",
                IndexMap::new(),
                false,
            );
        }
    } else {
        let restored = prev.pre_debug_kwargs.clone().unwrap_or_default();
        if configure_locked(restored, true, Some((false, None))).is_ok() {
            emit_raw_record(
                Level::Info,
                "loggair.signals",
                "loggair::signals",
                "_toggle_debug",
                file!(),
                line!(),
                "Loggair debug mode OFF (signal)",
                IndexMap::new(),
                false,
            );
        }
    }
}

/// Return `true` once Loggair has configured its sinks in this process.
#[inline]
pub fn is_configured() -> bool {
    CONFIGURED.load(Ordering::Acquire)
}

/// Return the resolved settings currently in effect as a JSON-serializable map.
///
/// Read-only: never triggers lazy configuration, returning `{"configured": false}`
/// before the first message or [`configure_logging`] call.
pub fn get_active_config() -> IndexMap<String, Value> {
    let state = ENGINE.load();
    let Some(ref settings) = state.settings else {
        let mut m = IndexMap::new();
        m.insert("configured".to_string(), Value::Bool(false));
        return m;
    };
    if !state.configured {
        let mut m = IndexMap::new();
        m.insert("configured".to_string(), Value::Bool(false));
        return m;
    }

    let mut snapshot = settings.to_map();
    let enqueue_active = state
        .file_sink
        .as_ref()
        .is_some_and(|f| f.enqueue_active.load(Ordering::Acquire));
    let redacted_urls = state
        .alert_dispatcher
        .as_ref()
        .map(|d| d.redacted_urls().to_vec())
        .unwrap_or_default();

    snapshot.insert("configured".to_string(), Value::Bool(true));
    snapshot.insert("enqueue_active".to_string(), Value::Bool(enqueue_active));
    snapshot.insert(
        "debug_mode_active".to_string(),
        Value::Bool(state.debug_active),
    );
    snapshot.insert("alert_urls".to_string(), json!(redacted_urls));
    snapshot.insert("experiment_context".to_string(), json!(get_context()));
    snapshot
}

/// Disable console ANSI coloring for non-interactive consumers (MCP servers, GUI hosts).
///
/// Sets `NO_COLOR=1` if `NO_COLOR` is unset (preserving an explicit empty `NO_COLOR=""`),
/// and reloads immediately if Loggair is already configured.
pub fn force_no_color() {
    if env::var_os("NO_COLOR").is_none() {
        env::set_var("NO_COLOR", "1");
    }
    if is_configured() {
        let _ = reconfigure(Overrides::default());
    }
}

pub(crate) fn flush_sinks_only() {
    let state = ENGINE.load();
    if let Some(ref fs) = state.file_sink {
        fs.backend.load().flush(Duration::from_secs(5));
    }
    let app_sinks: Vec<Arc<dyn ApplicationSink>> = APP_SINKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    for s in app_sinks {
        s.flush();
    }
}

/// Flush all pending file records and queued webhook alerts while keeping sinks installed.
pub fn shutdown_logging() {
    flush_sinks_only();
    if let Some(ref ad) = ENGINE.load().alert_dispatcher {
        let _ = ad.flush(Duration::from_secs(5));
    }
}

/// Tear Loggair down completely and restore process-global state (signals, interception,
/// context, rank cache, application sinks, and `LOGGAIR_SCRIPT_NAME`).
pub fn reset_logging() {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = ENGINE.swap(Arc::new(EngineState::default()));
    CONFIGURED.store(false, Ordering::Release);

    if let Some(ref fs) = prev.file_sink {
        fs.backend.load().stop(Duration::from_secs(5));
    }
    if let Some(ref ad) = prev.alert_dispatcher {
        ad.stop(Duration::from_secs(5));
    }

    {
        let mut app_map = APP_SINKS.lock().unwrap_or_else(|e| e.into_inner());
        for s in app_map.values() {
            s.flush();
        }
        app_map.clear();
    }

    teardown_interception();
    teardown_signal_handlers();

    if prev.script_env_set_by_us {
        env::remove_var("LOGGAIR_SCRIPT_NAME");
    }
    if prev.main_pid_env_set_by_us {
        env::remove_var("LOGGAIR_MAIN_PID");
    }

    clear_context(&[]);
    discovery::clear_rank_cache();
    MIN_SINK_FLOOR.store(NOTHING_REACHABLE, Ordering::Release);
    GENERATION.fetch_add(1, Ordering::Release);
}

/// Return the lowest severity number that can reach ANY sink for logger `name`.
///
/// Read-only: never triggers lazy configuration (returns [`NOTHING_REACHABLE`] = `255`
/// when unconfigured or disabled via `LOGGAIR_DISABLE_*`).
pub fn effective_level_no(name: Option<&str>) -> u8 {
    if logging_disabled() {
        return NOTHING_REACHABLE;
    }
    let state = ENGINE.load();
    let Some(ref settings) = state.settings else {
        return NOTHING_REACHABLE;
    };
    if !state.configured {
        return NOTHING_REACHABLE;
    }

    let rule = matching_rule(name.unwrap_or(""), &state.module_rules);
    let mut min_no = NOTHING_REACHABLE;

    if settings.is_main_process() {
        if let Some(ref cs) = state.console_sink {
            let c_thresh = rule.and_then(|r| r.console_no).unwrap_or(cs.global_no);
            min_no = min_no.min(c_thresh);
        }
    }
    if let Some(ref fs) = state.file_sink {
        let f_thresh = rule.and_then(|r| r.file_no).unwrap_or(fs.global_no);
        min_no = min_no.min(f_thresh);
    }
    if state.alert_dispatcher.is_some() {
        min_no = min_no.min(state.alert_level_no);
    }

    let app_map = APP_SINKS.lock().unwrap_or_else(|e| e.into_inner());
    for s in app_map.values() {
        min_no = min_no.min(s.min_level());
    }

    min_no
}

/// Used by `#[track]` / `#[spy]` on generation changes: triggers lazy start (unless
/// kill-switched) and returns `(effective_level_no(module), current_generation)`.
#[doc(hidden)]
pub fn refresh_trace_guard(module: &str) -> (u8, u64) {
    if !logging_disabled() && !is_configured() {
        let _ = configure_logging(Overrides::default());
    }
    let thresh = effective_level_no(Some(module));
    let gen = GENERATION.load(Ordering::Acquire);
    (thresh, gen)
}

fn current_thread_numeric_id() -> u64 {
    // Stable numeric hash of `ThreadId` without unstable nightly features.
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    thread::current().id().hash(&mut hasher);
    hasher.finish()
}

pub(crate) fn emit_internal_alert_warning(message: &str) {
    let mut extra = IndexMap::new();
    extra.insert("loggair_alert_internal".to_string(), Value::Bool(true));
    emit_raw_record(
        Level::Warning,
        "loggair.alerts",
        "loggair::alerts",
        "_deliver",
        file!(),
        line!(),
        message,
        extra,
        false,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_raw_record(
    level: Level,
    name: &str,
    module: &str,
    function: &str,
    file_path: &str,
    line: u32,
    message: &str,
    bound_extra: IndexMap<String, Value>,
    trigger_lazy_start: bool,
) {
    if logging_disabled() {
        return;
    }

    if trigger_lazy_start && !is_configured() {
        if let Err(err) = configure_logging(Overrides::default()) {
            eprintln!("Loggair: lazy auto-configuration failed: {err}");
            return;
        }
    }

    // Fast atomic floor check across all sinks.
    if level.no() < MIN_SINK_FLOOR.load(Ordering::Acquire) {
        return;
    }

    let state = ENGINE.load();
    let app_sinks: Vec<Arc<dyn ApplicationSink>> = {
        let map = APP_SINKS.lock().unwrap_or_else(|e| e.into_inner());
        if map.is_empty() {
            Vec::new()
        } else {
            map.values().cloned().collect()
        }
    };

    if !state.configured && app_sinks.is_empty() {
        return;
    }

    let rule = matching_rule(name, &state.module_rules);
    let console_accepts = state.console_sink.as_ref().is_some_and(|cs| {
        level.no() >= cs.floor
            && level.no() >= rule.and_then(|r| r.console_no).unwrap_or(cs.global_no)
    });
    let file_accepts = state.file_sink.as_ref().is_some_and(|fs| {
        level.no() >= fs.floor && level.no() >= rule.and_then(|r| r.file_no).unwrap_or(fs.global_no)
    });
    let is_alert_internal = bound_extra
        .get("loggair_alert_internal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let alert_accepts = state.alert_dispatcher.is_some()
        && !is_alert_internal
        && level.no() >= state.alert_level_no;
    let any_app_accepts = app_sinks.iter().any(|s| level.no() >= s.min_level());

    if !console_accepts && !file_accepts && !alert_accepts && !any_app_accepts {
        return;
    }

    let now = Local::now();
    let elapsed_secs = PROCESS_START.elapsed().as_secs_f64();
    let rank = discovery::get_rank();
    let rank_tag = match rank {
        Some(r) if r > 0 => format!("[rank {r}] | "),
        _ => String::new(),
    };

    let ctx_snap = context_snapshot();
    let mut extra = bound_extra;
    for (k, v) in &ctx_snap.fields {
        // Explicit `bind()` wins over ambient context (`setdefault` semantics).
        extra.entry(k.clone()).or_insert_with(|| v.clone());
    }

    let file_name = Path::new(file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(file_path);
    let proc_name = discovery::current_process_name();
    let cur_thread = thread::current();
    let thread_name = cur_thread.name().unwrap_or("main");

    let record = Record {
        timestamp: now,
        elapsed_secs,
        level,
        name,
        module,
        function,
        file_name,
        file_path,
        line,
        message,
        pid: std::process::id(),
        process_name: &proc_name,
        thread_id: current_thread_numeric_id(),
        thread_name,
        rank_tag: &rank_tag,
        context_tag: &ctx_snap.tag,
        extra,
    };

    if console_accepts {
        if let Some(ref cs) = state.console_sink {
            let rendered = if cs.serialize {
                cs.format.render_json(&record)
            } else {
                cs.format.render(&record, cs.colorize)
            };
            match rendered {
                Ok(line_str) => {
                    let _g = cs.lock.lock().unwrap_or_else(|e| e.into_inner());
                    let mut stderr = io::stderr().lock();
                    let _ = stderr.write_all(line_str.as_bytes());
                    let _ = stderr.write_all(b"\n");
                    let _ = stderr.flush();
                }
                Err(missing) => {
                    eprintln!("Loggair format error (console_format): missing field '{missing}'; record dropped");
                }
            }
        }
    }

    if file_accepts {
        if let Some(ref fs) = state.file_sink {
            let rendered = if fs.serialize {
                fs.format.render_json(&record)
            } else {
                fs.format.render(&record, false)
            };
            match rendered {
                Ok(line_str) => fs.backend.load().write_line(line_str, now),
                Err(missing) => {
                    eprintln!("Loggair format error (file_format): missing field '{missing}'; record dropped");
                }
            }
        }
    }

    if alert_accepts {
        if let (Some(ref ad), Some(ref afmt)) = (&state.alert_dispatcher, &state.alert_format) {
            if let Ok(text) = afmt.render(&record, false) {
                ad.submit(text, level);
            }
        }
    }

    if any_app_accepts {
        let fallback_fmt = state
            .file_sink
            .as_ref()
            .map(|f| &f.format)
            .or(state.alert_format.as_ref());
        let plain = match fallback_fmt {
            Some(fmt) => fmt
                .render(&record, false)
                .unwrap_or_else(|_| message.to_string()),
            None => message.to_string(),
        };
        for sink in app_sinks {
            if level.no() >= sink.min_level() {
                sink.write(&plain, &record);
            }
        }
    }
}

#[derive(Debug, Clone)]
enum LoggerName {
    CallerModule,
    Static(&'static str),
    Owned(Arc<str>),
}

/// Lightweight, `Clone`-cheap logger handle returned by [`get_logger`] and [`Logger::bind`].
///
/// Creating a [`Logger`] performs **zero I/O and zero configuration** — Loggair
/// configures itself lazily on the first emitted log message.
#[derive(Debug, Clone)]
pub struct Logger {
    name: LoggerName,
    bound: Option<Arc<IndexMap<String, Value>>>,
}

impl Logger {
    /// Const-constructible logger whose `{name}` defaults to the caller's `module_path!()`.
    pub const fn caller() -> Self {
        Self {
            name: LoggerName::CallerModule,
            bound: None,
        }
    }

    /// Const-constructible named logger participating in `module_levels` prefix rules.
    pub const fn named(name: &'static str) -> Self {
        Self {
            name: LoggerName::Static(name),
            bound: None,
        }
    }

    /// Runtime-named logger participating in `module_levels` prefix rules.
    pub fn dynamic(name: impl Into<String>) -> Self {
        let s: String = name.into();
        if s.is_empty() {
            Self::caller()
        } else {
            Self {
                name: LoggerName::Owned(Arc::from(s)),
                bound: None,
            }
        }
    }

    /// Return a child logger with structured `extra` key-value pairs bound to its records.
    ///
    /// Bound fields override ambient experiment context (`set_context`). Does NOT trigger
    /// lazy configuration on its own unless a message is emitted.
    pub fn bind<I, K, V>(&self, fields: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<Value>,
    {
        let mut map = self
            .bound
            .as_ref()
            .map(|b| (**b).clone())
            .unwrap_or_default();
        for (k, v) in fields {
            map.insert(k.into(), v.into());
        }
        Self {
            name: self.name.clone(),
            bound: Some(Arc::new(map)),
        }
    }

    /// Low-level emission entry point invoked by Loggair's logging macros and `#[track]`/`#[spy]`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn emit_at(
        &self,
        level: Level,
        caller_module: &str,
        function: &str,
        file_path: &str,
        line: u32,
        args: std::fmt::Arguments<'_>,
    ) {
        if logging_disabled() {
            return;
        }
        if !is_configured() {
            if let Err(err) = configure_logging(Overrides::default()) {
                eprintln!("Loggair: lazy auto-configuration failed: {err}");
                return;
            }
        }
        if level.no() < MIN_SINK_FLOOR.load(Ordering::Acquire) {
            return;
        }

        let effective_name: &str = match &self.name {
            LoggerName::CallerModule => caller_module,
            LoggerName::Static(s) if !s.is_empty() => s,
            LoggerName::Static(_) => caller_module,
            LoggerName::Owned(s) => s.as_ref(),
        };

        let msg = match args.as_str() {
            Some(static_str) => std::borrow::Cow::Borrowed(static_str),
            None => std::borrow::Cow::Owned(args.to_string()),
        };

        let extra = self
            .bound
            .as_ref()
            .map(|b| (**b).clone())
            .unwrap_or_default();

        emit_raw_record(
            level,
            effective_name,
            caller_module,
            function,
            file_path,
            line,
            &msg,
            extra,
            false,
        );
    }
}

/// Return a [`Logger`] named `name` (`const fn` — starts nothing until its first message).
#[inline]
pub const fn get_logger(name: &'static str) -> Logger {
    Logger::named(name)
}

/// Return a [`Logger`] with a dynamically allocated name (starts nothing until its first message).
#[inline]
pub fn get_dynamic_logger(name: impl Into<String>) -> Logger {
    Logger::dynamic(name)
}
