mod common;

use std::env;
use std::fs::{self, File};
use std::io::Read as _;

use flate2::read::GzDecoder;
use loggair::{
    add_sink, clear_context, configure_logging, context, debug, effective_level_no, force_no_color,
    get_active_config, get_context, get_logger, info, is_configured, reconfigure, remove_sink,
    reset_logging, set_context, shutdown_logging, upgrade_to_enqueue, warning, CompressionFormat,
    Overrides, DEFAULT_FILE_FORMAT, NOTHING_REACHABLE,
};
use serde_json::Value;

#[test]
fn deferred_start_configures_on_first_message_not_get_logger() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("lazy_logs");
    env::set_var("LOGGAIR_DIR", &log_dir);
    env::set_var("LOGGAIR_SCRIPT_NAME", "deferred_app");

    // Asking for a logger or binding fields starts NOTHING.
    let lib_logger = get_logger("mypkg.sub");
    let bound = lib_logger.bind([("req_id", "abc")]);
    assert!(!is_configured());
    assert!(!log_dir.exists());
    assert_eq!(
        get_active_config().get("configured"),
        Some(&Value::Bool(false))
    );
    assert_eq!(effective_level_no(Some("mypkg.sub")), NOTHING_REACHABLE);

    // First message starts Loggair and writes both the init banner and the caller's message.
    info!(bound, "first real message");
    shutdown_logging();

    assert!(is_configured());
    let log_content = fs::read_to_string(log_dir.join("deferred_app.log")).unwrap();
    assert!(log_content.contains("Loggair initialized: deferred_app.log"));
    assert!(log_content
        .contains("mypkg.sub:deferred_start_configures_on_first_message_not_get_logger:"));
    assert!(log_content.contains("first real message"));
}

#[test]
fn application_sinks_survive_configure_reconfigure_and_pivot() {
    let iso = common::IsolatedTest::new();
    let dir_a = iso.work_dir().join("logs_a");
    let dir_b = iso.work_dir().join("logs_b");

    let mem = common::MemorySink::new(loggair::Level::Warning.no());
    let sink_id = add_sink(mem.clone());

    let log = get_logger("myapp");
    configure_logging(Overrides {
        log_dir: Some(dir_a.clone()),
        script_name: Some("pivot_test".into()),
        ..Default::default()
    })
    .unwrap();
    warning!(log, "warn one");

    // Reconfigure + pivot to a second log directory: `mem` must remain attached.
    reconfigure(Overrides {
        log_dir: Some(dir_b.clone()),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();
    warning!(log, "warn two");
    force_no_color();
    warning!(log, "warn three");
    shutdown_logging();

    let captured = mem.records();
    assert_eq!(captured.len(), 3);
    assert!(captured[0].contains("warn one"));
    assert!(captured[1].contains("warn two"));
    assert!(captured[2].contains("warn three"));

    // Pivot moved `logs_a/pivot_test.log` content into `logs_b/pivot_test.log`.
    assert!(!dir_a.join("pivot_test.log").exists());
    let final_text = fs::read_to_string(dir_b.join("pivot_test.log")).unwrap();
    assert!(final_text.contains("warn one"));
    assert!(final_text.contains("warn three"));

    assert!(remove_sink(sink_id));
    warning!(log, "warn four after remove");
    assert_eq!(mem.records().len(), 3);
}

#[test]
fn non_zero_rank_has_no_console_sink_and_stamps_rank_tag_in_file() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("rank_logs");
    env::set_var("RANK", "2");

    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("ddp_job".into()),
        file_format: Some(format!("{DEFAULT_FILE_FORMAT} | extra={{extra}}")),
        ..Default::default()
    })
    .unwrap();

    let log = get_logger("trainer");
    info!(log, "hello from rank two");
    shutdown_logging();

    let text = fs::read_to_string(log_dir.join("ddp_job.log")).unwrap();
    // Rank 2 does not print/log the main-process init banner, and stamps `[rank 2] | `.
    assert!(!text.contains("Loggair initialized"));
    assert!(text.contains("| [rank 2] | trainer:"));
    assert!(text.contains("hello from rank two"));
}

#[test]
fn module_levels_longest_prefix_promotion_and_workers_only_floor() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("mod_logs");
    iso.write_file(
        "loggair.yaml",
        r#"
file_level: "ERROR"
console_level: "ERROR"
module_levels:
  "pkg":
    file: "WARNING"
  "pkg.sub":
    file: "DEBUG"
  "worker.only":
    file: "TRACE"
    workers_only: true
"#,
    );

    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("rules".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    // `pkg::sub::leaf` normalizes to `pkg.sub.leaf` -> matches `pkg.sub` (DEBUG = 10)
    assert_eq!(effective_level_no(Some("pkg::sub::leaf")), 10);
    // `pkg::subway` does NOT match `pkg.sub` -> falls back to `pkg` (WARNING = 30)
    assert_eq!(effective_level_no(Some("pkg::subway")), 30);
    // Unrelated logger uses global ERROR = 40
    assert_eq!(effective_level_no(Some("other")), 40);
    // `workers_only` is inert in MainProcess...
    assert_eq!(effective_level_no(Some("worker.only")), 40);
    // ...yet `MIN_SINK_FLOOR` includes `workers_only` (TRACE = 5) so forked workers inherit it!
    assert_eq!(
        loggair::__private::MIN_SINK_FLOOR.load(std::sync::atomic::Ordering::Acquire),
        5
    );

    let log_sub = get_logger("pkg::sub::leaf");
    let log_subway = get_logger("pkg::subway");
    let log_worker_rule = get_logger("worker.only");
    debug!(log_sub, "promoted debug kept");
    debug!(log_subway, "subway debug dropped");
    warning!(log_subway, "subway warning kept");
    debug!(log_worker_rule, "worker-only dropped in main");

    // Simulate a worker process checking the same rules.
    env::set_var("LOGGAIR_PROCESS_NAME", "DataLoaderWorker-1");
    assert_eq!(effective_level_no(Some("worker.only")), 5);
    debug!(log_worker_rule, "worker-only kept in worker");
    shutdown_logging();

    let text = fs::read_to_string(log_dir.join("rules.log")).unwrap();
    assert!(text.contains("promoted debug kept"));
    assert!(!text.contains("subway debug dropped"));
    assert!(text.contains("subway warning kept"));
    assert!(!text.contains("worker-only dropped in main"));
    assert!(text.contains("worker-only kept in worker"));
}

#[test]
fn startup_rotation_compression_runtime_rotation_and_safe_retention_sweep() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("rot_logs");
    fs::create_dir_all(&log_dir).unwrap();

    // Another live process's bare `{name}.log` MUST NEVER be deleted by startup sweeps!
    let other_live = log_dir.join("other_service.log");
    fs::write(&other_live, "live service output\n").unwrap();

    // Seed an existing log file so startup rotation archives + gz-compresses it.
    let main_log = log_dir.join("rot_app.log");
    fs::write(&main_log, "previous run line\n").unwrap();

    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("rot_app".into()),
        rotation_on_startup: Some(true),
        retention: Some(2),
        compression: Some(CompressionFormat::Gz),
        rotation: Some("220 B".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    let log = get_logger("rot");
    for idx in 0..8 {
        info!(
            log,
            "runtime rotation payload line number {idx:03} padding-xxxx"
        );
    }
    shutdown_logging();

    // `other_service.log` is untouched.
    assert!(other_live.is_file());
    assert_eq!(
        fs::read_to_string(&other_live).unwrap(),
        "live service output\n"
    );

    // At most `retention = 2` `.gz` archives exist for stem `rot_app`, and each is valid gzip!
    let gz_archives: Vec<_> = fs::read_dir(&log_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rot_app.") && n.ends_with(".log.gz"))
        })
        .collect();
    assert_eq!(gz_archives.len(), 2);

    let mut decoded = String::new();
    GzDecoder::new(File::open(&gz_archives[0]).unwrap())
        .read_to_string(&mut decoded)
        .unwrap();
    assert!(!decoded.is_empty());

    // Also verify `.zip` startup compression works cleanly.
    reset_logging();
    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("rot_app".into()),
        rotation_on_startup: Some(true),
        retention: Some(3),
        compression: Some(CompressionFormat::Zip),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();
    shutdown_logging();

    let has_zip = fs::read_dir(&log_dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().ends_with(".log.zip"));
    assert!(has_zip);
}

#[test]
fn worker_files_kill_switches_lazy_enqueue_serialize_and_context() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("wf_logs");

    // 1. Kill switch prevents lazy configure & directory creation.
    env::set_var("LOGGAIR_DISABLE_LOGGING", "true");
    env::set_var("LOGGAIR_DIR", &log_dir);
    let killed = get_logger("killed");
    info!(killed, "must not write anywhere");
    assert!(!is_configured());
    assert!(!log_dir.exists());
    env::remove_var("LOGGAIR_DISABLE_LOGGING");

    // 2. Worker-only file naming (`app.rank2.worker-1.log`).
    env::set_var("RANK", "2");
    env::set_var("LOGGAIR_PROCESS_NAME", "Worker 1");
    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("train".into()),
        worker_files: Some(true),
        serialize: Some(true),
        enqueue: Some(true),
        ..Default::default()
    })
    .unwrap();

    // Child process started with `enqueue = true` activates queue immediately, and `serialize` forces colorize = false.
    let active = get_active_config();
    assert_eq!(active.get("enqueue_active"), Some(&Value::Bool(true)));
    assert_eq!(active.get("colorize"), Some(&Value::Bool(false)));

    set_context([("epoch", Value::from(3)), ("step", Value::from(120))]);
    {
        let _guard = context([("phase", Value::from("val"))]);
        let bound = get_logger("eval").bind([("step", Value::from(999))]);
        info!(bound, "structured record");
    }
    // Guard restored snapshot: `phase` is gone, `epoch` & `step` remain.
    assert!(!get_context().contains_key("phase"));
    assert_eq!(get_context().get("epoch"), Some(&Value::from(3)));
    clear_context(&["step"]);
    assert!(!get_context().contains_key("step"));
    shutdown_logging();

    let worker_file = log_dir.join("train.rank2.worker-1.log");
    assert!(worker_file.is_file());
    let line = fs::read_to_string(&worker_file).unwrap();
    let parsed: Value = serde_json::from_str(line.lines().next().unwrap()).unwrap();
    assert_eq!(parsed["record"]["message"], "structured record");
    assert_eq!(parsed["record"]["extra"]["epoch"], 3);
    // Explicit `bind(step=999)` won over ambient `step=120`.
    assert_eq!(parsed["record"]["extra"]["step"], 999);
    assert_eq!(parsed["record"]["extra"]["phase"], "val");

    // 3. MainProcess lazy enqueue starts false, then upgrades on `upgrade_to_enqueue()`.
    reset_logging();
    env::remove_var("RANK");
    env::remove_var("LOGGAIR_PROCESS_NAME");
    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("lazy_q".into()),
        enqueue: Some(true),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        get_active_config().get("enqueue_active"),
        Some(&Value::Bool(false))
    );
    upgrade_to_enqueue();
    assert_eq!(
        get_active_config().get("enqueue_active"),
        Some(&Value::Bool(true))
    );
    info!("written via upgraded queue");
    shutdown_logging();
    let q_text = fs::read_to_string(log_dir.join("lazy_q.log")).unwrap();
    assert!(q_text.contains("written via upgraded queue"));
}
