//! `loggair` — read-only installation and configuration diagnostic CLI.
//!
//! Mirrors Python `python -m loggair` (`loggair.__main__`): prints version, platform,
//! process & detected distributed rank (with deciding env source), config-file
//! candidates, merged file config, and resolved settings (with `alert_urls` masked),
//! WITHOUT creating directories, rotating logs, or installing sinks.
//!
//! Exits `0` on valid configuration, `1` on configuration resolution errors, and `2`
//! on CLI usage errors.

use std::process::ExitCode;

use serde_json::Value;

fn print_usage() {
    println!("usage: loggair [--json] [-h | --help]");
    println!();
    println!("Loggair installation & configuration diagnostic (read-only).");
    println!();
    println!("options:");
    println!("  --json       emit the report as a single JSON object");
    println!("  -h, --help   show this help message and exit");
}

fn print_human(report: &indexmap::IndexMap<String, Value>) {
    let ver = report
        .get("loggair")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let platform = report
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    println!("loggair {ver}  (rust)");
    println!("platform: {platform}");

    if let Some(proc_obj) = report.get("process").and_then(Value::as_object) {
        let name = proc_obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("MainProcess");
        let pid = proc_obj.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let rank_desc = match proc_obj.get("rank").and_then(Value::as_u64) {
            Some(r) => {
                let src = proc_obj
                    .get("rank_source")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                format!("{r}  (from {src})")
            }
            None => "none detected (single-process, or rank 0 by default)".to_string(),
        };
        println!("process:  {name} (pid {pid})");
        println!("rank:     {rank_desc}");
    }

    println!();
    println!("config files (highest priority first):");
    if let Some(files) = report.get("config_files").and_then(Value::as_array) {
        for entry in files {
            let found = entry.get("found").and_then(Value::as_bool).unwrap_or(false);
            let path = entry.get("path").and_then(Value::as_str).unwrap_or("");
            let marker = if found { "found" } else { "not found" };
            println!("  [{marker:>9}] {path}");
        }
    }

    let merged_str = match report.get("merged_file_config") {
        Some(Value::Object(m)) if m.is_empty() => {
            "(empty — defaults and env vars only)".to_string()
        }
        Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string()),
        None => "(empty — defaults and env vars only)".to_string(),
    };
    println!("merged file config: {merged_str}");
    println!();

    if let Some(err) = report.get("resolution_error").and_then(Value::as_str) {
        println!("CONFIGURATION ERROR: {err}");
        return;
    }

    println!("resolved settings (args omitted — env > files > defaults):");
    if let Some(resolved) = report.get("resolved").and_then(Value::as_object) {
        for (k, v) in resolved {
            let s = serde_json::to_string(v).unwrap_or_else(|_| "null".to_string());
            println!("  {k}: {s}");
        }
    }
    println!();

    let configured = report
        .get("configured_in_this_process")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let state = if configured {
        "already configured in this process"
    } else {
        "not configured"
    };
    println!(
        "in-process state: {state} (this diagnostic never configures, rotates, or creates directories)"
    );
}

fn main() -> ExitCode {
    let mut json_mode = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--json" => json_mode = true,
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("loggair: unrecognized argument '{other}'");
                eprintln!("Try 'loggair --help' for more information.");
                return ExitCode::from(2);
            }
        }
    }

    let report = loggair::collect_diagnostic_report();
    let has_error = report.contains_key("resolution_error");

    if json_mode {
        match serde_json::to_string_pretty(&report) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("loggair: failed to serialize diagnostic report: {e}");
                return ExitCode::from(1);
            }
        }
    } else {
        print_human(&report);
    }

    if has_error {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
