//! Multiprocess distributed-rank logging example (mirrors `examples/mp_demo.py`).
//!
//! Spawns 4 child worker processes (`RANK=0..3`) writing into one shared log file:
//! rank 0 prints to `stderr`, every rank writes to `mp_demo.log` (non-zero ranks
//! tagged `[rank N]`), and the parent asserts every worker record landed cleanly.
//!
//! Run with:
//!     cargo run --example mp_demo

use std::env;
use std::fs;
use std::process::Command;

use loggair::{
    configure_logging, get_dynamic_logger, get_logger, info, shutdown_logging, success, warning,
    Overrides,
};

fn run_worker(rank: u32, log_dir: &str) {
    env::set_var("RANK", rank.to_string());
    configure_logging(Overrides {
        log_dir: Some(log_dir.into()),
        script_name: Some("mp_demo".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .expect("configure worker");

    let logger = get_dynamic_logger(format!("worker_{rank}"));
    info!(logger, "Worker {rank} starting task...");
    if rank % 2 == 0 {
        success!(logger, "Worker {rank} completed task successfully.");
    } else {
        warning!(logger, "Worker {rank} encountered a minor issue.");
    }
    shutdown_logging();
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() == 4 && args[1] == "--worker" {
        let rank: u32 = args[2].parse().expect("rank u32");
        run_worker(rank, &args[3]);
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let log_dir = tmp.path().join("demo_logs");
    let log_dir_str = log_dir.to_string_lossy().into_owned();

    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("mp_demo".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .expect("configure main");

    let main_logger = get_logger("main");
    info!(main_logger, "Main process starting demo with 4 workers...");

    let exe = env::current_exe().expect("current_exe");
    let mut children = Vec::with_capacity(4);
    for rank in 0..4 {
        let child = Command::new(&exe)
            .args(["--worker", &rank.to_string(), &log_dir_str])
            .spawn()
            .expect("spawn worker");
        children.push(child);
    }

    for mut child in children {
        let status = child.wait().expect("wait worker");
        assert!(status.success(), "worker exited with {status}");
    }

    success!(main_logger, "Demo completed.");
    shutdown_logging();

    let content = fs::read_to_string(log_dir.join("mp_demo.log")).expect("read mp_demo.log");
    for rank in 0..4 {
        assert!(
            content.contains(&format!("Worker {rank} starting task...")),
            "missing worker {rank} record in:\n{content}"
        );
    }
    assert!(content.contains("[rank 1] | worker_1:"));
    assert!(content.contains("[rank 3] | worker_3:"));
}
