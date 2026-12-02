# Loggair (Rust)

Multiprocess-safe, rank-aware logging for High-Performance Computing and Machine
Learning in Rust — compatible on disk and wire with Python
[`loggair`](https://github.com/Gearlux/loggair).

## Quick start

```rust
use loggair::{debug, get_logger, info, success, Logger};

static LOGGER: Logger = get_logger(module_path!());

fn main() {
    info!(LOGGER, "Starting training loop...");
    debug!(LOGGER, "batch_size={} lr={}", 32, 0.001);
    success!(LOGGER, "Model checkpoint saved!");
}
```

- **Deferred start:** `get_logger()` is a `const fn` performing zero I/O; sinks
  initialize on the first logged message.
- **Distributed-rank aware:** Rank 0 prints to `stderr`; every rank writes to
  `./logs/<bin>.log` tagged `[rank N]` (`RANK`, `SLURM_PROCID`, Open MPI, MPICH,
  PMIx, MVAPICH2, `LOCAL_RANK`).
- **Shared configuration hierarchy:** `Overrides` > `LOGGAIR_*` env > `loggair.yaml` >
  `Cargo.toml` (`[package.metadata.loggair]`) > `pyproject.toml` (`[tool.loggair]`) >
  `~/.config/loggair/config.yaml` > defaults.
- **Call tracing:** `#[track]` and `#[spy]` emit at `TRAIL` (severity 7) across
  sync functions, `async fn`, and `impl` blocks, gated by an atomic generation cache.
- **Ecosystem interception:** Bridges standard `log` and `tracing` events into the
  same rank-filtered sinks.

Full documentation: <https://github.com/Gearlux/loggair/blob/main/docs/rust.md>.
