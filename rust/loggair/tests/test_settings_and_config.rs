mod common;

use std::env;
use std::path::PathBuf;

use indexmap::IndexMap;
use loggair::{
    configure_logging_map, is_configured, resolve_settings, resolve_settings_map, LoggairError,
    Overrides, DOCUMENTED_SETTINGS, OVERRIDABLE, SECRET, VERSION,
};
use regex::Regex;
use serde_json::{json, Value};

const PUBLIC_KEYS: &[&str] = &[
    "log_dir",
    "script_name",
    "log_file",
    "file_level",
    "console_level",
    "module_levels",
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
    "is_main_process",
    "rank",
];

#[test]
fn version_matches_cargo_metadata() {
    assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
    assert!(!VERSION.is_empty());
}

#[test]
fn every_override_key_matches_documented_overridable_settings() {
    let from_specs: Vec<&str> = DOCUMENTED_SETTINGS
        .iter()
        .filter(|s| s.overridable)
        .map(|s| s.name)
        .collect();
    assert_eq!(from_specs.as_slice(), OVERRIDABLE);
}

#[test]
fn to_map_keeps_the_public_vocabulary_and_its_exact_order() {
    let _iso = common::IsolatedTest::new();
    let settings = resolve_settings(&Overrides::default()).expect("resolve");
    let map = settings.to_map();
    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
    assert_eq!(keys.as_slice(), PUBLIC_KEYS);
}

#[test]
fn to_map_is_json_serializable_and_omits_secrets() {
    let _iso = common::IsolatedTest::new();
    let settings = resolve_settings(&Overrides {
        alert_urls: Some(vec!["json://localhost/a".to_string()]),
        ..Default::default()
    })
    .expect("resolve");

    let public = settings.to_map();
    let serialized = serde_json::to_string(&public).expect("json");
    assert!(!serialized.contains("localhost/a"));
    assert!(!public.contains_key("alert_urls"));
    assert!(SECRET.contains(&"alert_urls"));
    assert_eq!(settings.alert_urls(), &["json://localhost/a".to_string()]);
}

#[test]
fn unknown_setting_is_refused_by_name_before_any_side_effect() {
    let _iso = common::IsolatedTest::new();
    let mut bad = IndexMap::new();
    bad.insert("retentoin".to_string(), json!(3));

    let err = resolve_settings_map(&bad).expect_err("must reject typo");
    assert!(matches!(err, LoggairError::UnknownSetting { .. }));
    assert!(err.to_string().contains("retentoin"));

    let cfg_err = configure_logging_map(&bad, false).expect_err("must reject typo");
    assert!(cfg_err.to_string().contains("retentoin"));
    assert!(!is_configured());
}

#[test]
fn none_override_falls_through_to_env_files_and_defaults() {
    let _iso = common::IsolatedTest::new();
    env::set_var("LOGGAIR_RETENTION", "9");
    let mut map = IndexMap::new();
    map.insert("retention".to_string(), Value::Null);

    assert_eq!(resolve_settings_map(&map).expect("resolve").retention(), 9);
    assert_eq!(
        resolve_settings(&Overrides::default())
            .expect("resolve")
            .retention(),
        9
    );
}

#[test]
fn every_setting_is_documented_in_example_yaml_and_reference() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let project_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("loggair project root");

    let example = std::fs::read_to_string(project_root.join("loggair.example.yaml"))
        .expect("read loggair.example.yaml");
    let reference = std::fs::read_to_string(project_root.join("docs").join("configuration.md"))
        .expect("read docs/configuration.md");

    let yaml_key_re = Regex::new(r"(?m)^#? ?([a-z_]+):").unwrap();
    let yaml_env_re = Regex::new(r"LOGGAIR_[A-Z_]+").unwrap();
    let ref_row_re = Regex::new(r"(?m)^\| `([a-z_]+)` \|").unwrap();

    let yaml_keys: std::collections::HashSet<String> = yaml_key_re
        .captures_iter(&example)
        .map(|c| c[1].to_string())
        .collect();
    let yaml_envs: std::collections::HashSet<String> = yaml_env_re
        .find_iter(&example)
        .map(|m| m.as_str().to_string())
        .collect();
    let ref_rows: std::collections::HashSet<String> = ref_row_re
        .captures_iter(&reference)
        .map(|c| c[1].to_string())
        .collect();

    let mut missing = Vec::new();
    for spec in DOCUMENTED_SETTINGS {
        if spec.config && !yaml_keys.contains(spec.name) {
            missing.push(format!("{}: no key in loggair.example.yaml", spec.name));
        }
        if let Some(env_var) = spec.env {
            if !yaml_envs.contains(env_var) {
                missing.push(format!(
                    "{}: {env_var} not mentioned in loggair.example.yaml",
                    spec.name
                ));
            }
            if !reference.contains(env_var) {
                missing.push(format!(
                    "{}: {env_var} not mentioned in docs/configuration.md",
                    spec.name
                ));
            }
        }
        if !ref_rows.contains(spec.name) {
            missing.push(format!("{}: no row in docs/configuration.md", spec.name));
        }
    }

    assert!(
        missing.is_empty(),
        "Documentation drift:\n{}",
        missing.join("\n")
    );
}

#[test]
fn config_hierarchy_and_shallow_merge_precedence() {
    let iso = common::IsolatedTest::new();

    // 1. XDG lowest layer
    let xdg_dir = iso.xdg_loggair_dir();
    std::fs::create_dir_all(&xdg_dir).unwrap();
    std::fs::write(
        xdg_dir.join("config.yaml"),
        "retention: 3\nconsole_level: ERROR\nmodule_levels:\n  pkg.xdg:\n    file: DEBUG\n",
    )
    .unwrap();
    let s1 = resolve_settings(&Overrides::default()).unwrap();
    assert_eq!(s1.retention(), 3);
    assert_eq!(s1.console_level(), "ERROR");
    assert!(s1.module_levels().contains_key("pkg.xdg"));

    // 2. Empty XDG_CONFIG_HOME="" falls back to ~/.config/loggair (regression pin)
    env::set_var("XDG_CONFIG_HOME", "");
    assert_eq!(
        resolve_settings(&Overrides::default()).unwrap().retention(),
        3
    );

    // 3. pyproject.toml overrides XDG
    iso.write_file(
        "pyproject.toml",
        "[tool.loggair]\nretention = 4\nconsole_level = \"WARNING\"\n",
    );
    assert_eq!(
        resolve_settings(&Overrides::default()).unwrap().retention(),
        4
    );

    // 4. Cargo.toml ([package.metadata.loggair]) overrides pyproject.toml
    iso.write_file(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[package.metadata.loggair]\nretention = 6\n",
    );
    assert_eq!(
        resolve_settings(&Overrides::default()).unwrap().retention(),
        6
    );

    // 5. Local loggair.yaml overrides Cargo.toml, honours falsy 0 / false, and shallow-replaces module_levels
    iso.write_file(
        "loggair.yaml",
        "retention: 0\nrotation_on_startup: false\nmodule_levels:\n  pkg.local:\n    file: TRAIL\n",
    );
    let s2 = resolve_settings(&Overrides::default()).unwrap();
    assert_eq!(s2.retention(), 0);
    assert!(!s2.rotation_on_startup());
    assert!(s2.module_levels().contains_key("pkg.local"));
    assert!(!s2.module_levels().contains_key("pkg.xdg"));

    // 6. Env overrides local YAML (and empty env var counts as unset)
    env::set_var("LOGGAIR_RETENTION", "");
    assert_eq!(
        resolve_settings(&Overrides::default()).unwrap().retention(),
        0
    );
    env::set_var("LOGGAIR_RETENTION", "12");
    assert_eq!(
        resolve_settings(&Overrides::default()).unwrap().retention(),
        12
    );

    // 7. Explicit Overrides argument wins over everything
    let s3 = resolve_settings(&Overrides {
        retention: Some(99),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(s3.retention(), 99);
}

#[test]
fn discovery_detects_mpi_and_topology_ranks_in_priority_order() {
    let _iso = common::IsolatedTest::new();
    assert_eq!(loggair::discovery::detect_rank(), (None, None));

    env::set_var("OMPI_COMM_WORLD_RANK", "3");
    assert_eq!(
        loggair::discovery::detect_rank(),
        (Some(3), Some("OMPI_COMM_WORLD_RANK"))
    );

    env::set_var("SLURM_PROCID", "2");
    assert_eq!(
        loggair::discovery::detect_rank(),
        (Some(2), Some("SLURM_PROCID"))
    );

    env::set_var("RANK", "1");
    assert_eq!(loggair::discovery::detect_rank(), (Some(1), Some("RANK")));

    for v in ["RANK", "SLURM_PROCID", "OMPI_COMM_WORLD_RANK"] {
        env::remove_var(v);
    }
    env::set_var("LOCAL_RANK", "2");
    env::set_var("NODE_RANK", "1");
    env::set_var("LOCAL_WORLD_SIZE", "4");
    assert_eq!(
        loggair::discovery::detect_rank(),
        (Some(6), Some("LOCAL_RANK (+NODE_RANK x LOCAL_WORLD_SIZE)"))
    );
}
