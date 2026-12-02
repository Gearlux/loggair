mod common;

use std::process::Command;

use serde_json::Value;

#[test]
fn diagnostic_cli_is_read_only_masks_secrets_and_exits_nonzero_on_invalid_config() {
    let iso = common::IsolatedTest::new();
    let bin = env!("CARGO_BIN_EXE_loggair");
    let target_log_dir = iso.work_dir().join("never_created_by_doctor");

    // 1. Valid configuration with rank + secret alert URL -> exit 0, no dir created, URL redacted.
    let output = Command::new(bin)
        .arg("--json")
        .current_dir(iso.work_dir())
        .env("LOGGAIR_DIR", &target_log_dir)
        .env("SLURM_PROCID", "3")
        .env("LOGGAIR_ALERT_URLS", "slack://tokA/tokB/tokC")
        .output()
        .expect("run loggair --json");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !target_log_dir.exists(),
        "diagnostic CLI must never create log_dir"
    );

    let report: Value = serde_json::from_slice(&output.stdout).expect("valid json report");
    assert_eq!(report["loggair"], env!("CARGO_PKG_VERSION"));
    assert_eq!(report["configured_in_this_process"], false);
    assert_eq!(report["process"]["rank"], 3);
    assert_eq!(report["process"]["rank_source"], "SLURM_PROCID");
    assert_eq!(
        report["resolved"]["alert_urls"],
        serde_json::json!(["slack://****"])
    );
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout_str.contains("tokA"));

    // 2. Human-readable mode prints summary cleanly.
    let human = Command::new(bin)
        .current_dir(iso.work_dir())
        .env("LOGGAIR_DIR", &target_log_dir)
        .output()
        .expect("run loggair human");
    assert!(human.status.success());
    let human_text = String::from_utf8_lossy(&human.stdout);
    assert!(human_text.contains("resolved settings"));
    assert!(!target_log_dir.exists());

    // 3. Invalid level -> exit 1 with `resolution_error` reported.
    let bad = Command::new(bin)
        .arg("--json")
        .current_dir(iso.work_dir())
        .env("LOGGAIR_FILE_LEVEL", "NOT_A_LEVEL")
        .output()
        .expect("run loggair with invalid level");
    assert_eq!(bad.status.code(), Some(1));
    let bad_report: Value = serde_json::from_slice(&bad.stdout).expect("valid error json");
    assert!(bad_report["resolution_error"]
        .as_str()
        .unwrap_or_default()
        .contains("NOT_A_LEVEL"));
}
