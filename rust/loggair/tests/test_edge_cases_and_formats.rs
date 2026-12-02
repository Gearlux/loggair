mod common;

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::time::Duration;

use chrono::Local;
use indexmap::IndexMap;
use loggair::{
    configure_logging, critical, debug, emit_warning, error, force_no_color, info, is_configured,
    reconfigure, reset_logging, resolve_settings, shutdown_logging, spy, success, trace, trail,
    warning, InterceptMode, Level, LoggairError, Overrides, RotationPolicy, SpyRender,
};

struct LegacyTaggedConfigurable;

impl SpyRender for LegacyTaggedConfigurable {
    fn render_spy_yaml(&self) -> Option<String> {
        // Invalid YAML document (`: : :` syntax error) forces block fallback + one-time warning.
        Some("_target_: LegacyModel\nbroken: [unclosed\n".to_string())
    }
}

struct SimpleCfg(&'static str);

impl SpyRender for SimpleCfg {
    fn render_spy_yaml(&self) -> Option<String> {
        Some(format!("_target_: {}\n", self.0))
    }
}

#[spy]
fn spy_legacy(c: &LegacyTaggedConfigurable) {
    let _ = c;
}

#[spy]
fn spy_containers(
    opt: Option<SimpleCfg>,
    btree: BTreeMap<String, SimpleCfg>,
    hmap: HashMap<String, SimpleCfg>,
    imap: IndexMap<String, SimpleCfg>,
    mut counter: usize,
    (left, right): (i32, i32),
) -> usize {
    counter += (left + right) as usize;
    let _ = (opt, btree, hmap, imap);
    counter
}

struct LineLocated;

#[spy]
impl LineLocated {
    fn first_method(&self) -> u32 {
        line!()
    }

    fn second_method(&self) -> u32 {
        line!()
    }
}

#[test]
fn impl_methods_stamp_each_methods_own_fn_line_not_impl_attribute_line() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("line_logs");
    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("lines".into()),
        file_level: Some("TRAIL".into()),
        console_level: Some("ERROR".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    let obj = LineLocated;
    let body_line_1 = obj.first_method();
    let body_line_2 = obj.second_method();
    shutdown_logging();

    let text = fs::read_to_string(log_dir.join("lines.log")).unwrap();
    // `first_method` fn signature is 1 line above `body_line_1`; `second_method` is 1 line above `body_line_2`.
    assert!(text.contains(&format!(
        ":first_method:{} | → LineLocated::first_method()",
        body_line_1 - 1
    )));
    assert!(text.contains(&format!(
        ":second_method:{} | → LineLocated::second_method()",
        body_line_2 - 1
    )));
}

#[test]
fn rotation_policy_parses_all_size_duration_clock_and_weekday_forms_and_rejects_bad_specs() {
    let now = Local::now();

    assert_eq!(
        RotationPolicy::parse("500 KB").unwrap(),
        RotationPolicy::SizeBytes(500_000)
    );
    assert_eq!(
        RotationPolicy::parse("2 MiB").unwrap(),
        RotationPolicy::SizeBytes(2 * 1_048_576)
    );
    assert_eq!(
        RotationPolicy::parse("hourly").unwrap(),
        RotationPolicy::Interval(Duration::from_secs(3600))
    );
    for valid in [
        "daily",
        "weekly",
        "monthly",
        "yearly",
        "00:00",
        "14:30:15",
        "monday",
        "friday at 12:00",
        "10 seconds",
        "5 minutes",
        "2 hours",
        "3 days",
        "1 week",
    ] {
        let p =
            RotationPolicy::parse(valid).unwrap_or_else(|e| panic!("failed to parse {valid}: {e}"));
        assert!(p.next_rollover(now).is_some());
    }

    for invalid in ["", "   ", "0 MB", "-5 KB", "every blue moon", "25:99"] {
        assert!(
            RotationPolicy::parse(invalid).is_err(),
            "expected error for {invalid:?}"
        );
    }
}

#[test]
fn format_validation_all_placeholders_and_all_eight_level_macros() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("fmt_logs");

    // Malformed markup fails fast at configure_logging time.
    for bad_fmt in [
        "<green>{message}",
        "<green>{message}</red>",
        "{message}</green>",
        "<notacolor>{message}</notacolor>",
        "{unclosed",
        "stray } brace",
    ] {
        let res = configure_logging(Overrides {
            log_dir: Some(log_dir.clone()),
            console_format: Some(bad_fmt.to_string()),
            ..Default::default()
        });
        assert!(
            matches!(res, Err(LoggairError::InvalidFormat { .. })),
            "expected InvalidFormat for {bad_fmt:?}, got {res:?}"
        );
    }

    // Rich custom format exercising every placeholder + alignment + escaped braces.
    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("all_levels".into()),
        file_level: Some("TRACE".into()),
        console_level: Some("CRITICAL".into()),
        file_format: Some(
            "{{lit}} {time:YY-MM-DD HH:mm:ss.SSSSSS ZZ} | {level:>8} | {module} | {file} | {file.path} | pid={process.id}:{process.name} | tid={thread.id}:{thread.name} | line={line:0>4} | {message}".into(),
        ),
        colorize: Some(true),
        ..Default::default()
    })
    .unwrap();

    trace!("m_trace");
    trail!("m_trail");
    debug!("m_debug");
    info!("m_info");
    success!("m_success");
    warning!("m_warning");
    error!("m_error");
    critical!("m_critical");
    shutdown_logging();

    let text = fs::read_to_string(log_dir.join("all_levels.log")).unwrap();
    assert!(text.contains("{lit}"));
    for msg in [
        "m_trace",
        "m_trail",
        "m_debug",
        "m_info",
        "m_success",
        "m_warning",
        "m_error",
        "m_critical",
    ] {
        assert!(text.contains(msg), "missing {msg} in:\n{text}");
    }

    // Nonexistent field in format drops record cleanly without crashing.
    reconfigure(Overrides {
        file_format: Some("{extra[missing_key]} | {message}".into()),
        ..Default::default()
    })
    .unwrap();
    info!("dropped due to missing extra key");
    shutdown_logging();
}

#[test]
fn module_levels_validation_errors_and_multiprocess_kill_switch_and_spy_containers() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("val_logs");

    for bad_yaml in [
        "module_levels: 42\n",
        "module_levels:\n  \"\":\n    file: INFO\n",
        "module_levels:\n  pkg: \"INFO\"\n",
        "module_levels:\n  pkg:\n    file: INFO\n    unknown_key: true\n",
        "module_levels:\n  pkg:\n    workers_only: true\n",
        "module_levels:\n  pkg:\n    file: INFO\n    workers_only: \"not_a_bool\"\n",
        "module_levels:\n  pkg:\n    file: BOGUS_LEVEL\n",
        "intercept: invalid_mode\n",
        "compression: bz2\n",
        "reload_signal: SIGDOESNOTEXIST\n",
    ] {
        iso.write_file("loggair.yaml", bad_yaml);
        assert!(
            resolve_settings(&Overrides::default()).is_err(),
            "expected validation error for:\n{bad_yaml}"
        );
    }
    fs::remove_file(iso.work_dir().join("loggair.yaml")).unwrap();

    // Workspace Cargo.toml metadata fallback + corrupt YAML graceful skip.
    iso.write_file("loggair.yml", ": : invalid yaml [");
    iso.write_file(
        "Cargo.toml",
        "[workspace.metadata.loggair]\nretention = 8\n",
    );
    assert_eq!(
        resolve_settings(&Overrides::default()).unwrap().retention(),
        8
    );
    fs::remove_file(iso.work_dir().join("loggair.yml")).unwrap();

    // `LOGGAIR_DISABLE_MULTIPROCESS_LOGGING=1`: MainProcess still logs, worker is disabled!
    env::set_var("LOGGAIR_DISABLE_MULTIPROCESS_LOGGING", "1");
    env::set_var("LOGGAIR_DIR", &log_dir);
    env::set_var("LOGGAIR_SCRIPT_NAME", "mp_gate");
    info!("main still logs");
    assert!(is_configured());
    shutdown_logging();

    reset_logging();
    env::set_var("LOGGAIR_PROCESS_NAME", "Worker-2");
    info!("worker suppressed before configure");
    assert!(!is_configured());
    env::remove_var("LOGGAIR_PROCESS_NAME");
    env::remove_var("LOGGAIR_DISABLE_MULTIPROCESS_LOGGING");

    // `NO_COLOR=""` (explicit empty) is respected by `force_no_color()`.
    env::set_var("NO_COLOR", "");
    force_no_color();
    assert_eq!(env::var("NO_COLOR").unwrap(), "");
    env::remove_var("NO_COLOR");

    // Spy container projections + legacy fallback block warning (emitted once).
    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("spy_extra".into()),
        file_level: Some("TRAIL".into()),
        console_level: Some("ERROR".into()),
        intercept: Some(InterceptMode::Off.to_string()),
        capture_warnings: Some(false),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    // With `intercept = off` and `capture_warnings = false`, `emit_warning` does not enter file sink.
    emit_warning("RuntimeWarning", "not captured", "x.rs", 1);

    let mut bt = BTreeMap::new();
    bt.insert("a".to_string(), SimpleCfg("ModelA"));
    let mut hm = HashMap::new();
    hm.insert("b".to_string(), SimpleCfg("ModelB"));
    let mut im = IndexMap::new();
    im.insert("c".to_string(), SimpleCfg("ModelC"));
    assert_eq!(
        spy_containers(Some(SimpleCfg("OptModel")), bt, hm, im, 10, (2, 3)),
        15
    );

    spy_legacy(&LegacyTaggedConfigurable);
    spy_legacy(&LegacyTaggedConfigurable);
    shutdown_logging();

    let spy_log = fs::read_to_string(log_dir.join("spy_extra.log")).unwrap();
    assert!(!spy_log.contains("RuntimeWarning"));
    assert!(spy_log.contains("opt={_target_: OptModel}"));
    assert!(spy_log.contains("btree={a: {_target_: ModelA}}"));
    // Warning about block fallback fired ONCE despite two `spy_legacy` calls.
    assert_eq!(
        spy_log
            .matches("SpyRender emitted a document plain YAML parsing refused")
            .count(),
        1
    );
    assert_eq!(Level::ALL.len(), 8);
}
