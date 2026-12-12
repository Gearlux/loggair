# Rust Guide

Loggair ships a native Rust implementation (`rust/loggair` and `rust/loggair-macros`)
with full configuration, file-format, rotation, JSON-serialization and diagnostic
parity with the Python package. Mixed Python and Rust jobs share `loggair.yaml`,
`~/.config/loggair/config.yaml`, `LOGGAIR_*` environment variables, and the same
log directory without conflict.

For setting semantics see the [configuration reference](configuration.md); for
ranks, worker files, rotation, JSON and alerting see the [operations guide](operations.md);
for call-tracing concepts see [call tracing](tracing.md); for design rationale see
[architecture decisions](architecture.md).

## Install

```toml
# Cargo.toml
[dependencies]
loggair = "0.3"
# With Slack, Discord, Teams, Telegram, and JSON webhook alerting:
# loggair = { version = "0.3", features = ["alerts"] }
```

Rust 1.80 or newer (2021 edition).

## Quick start

```rust
use loggair::{debug, get_logger, info, success, Logger};

// `const fn` — zero I/O, zero allocation, and zero configuration until first log call.
static LOGGER: Logger = get_logger(module_path!());

fn main() {
    info!(LOGGER, "Starting training loop...");
    debug!(LOGGER, "batch_size={} lr={}", 32, 0.001);
    success!(LOGGER, "Model checkpoint saved!");
}
```

Every level macro (`trace!`, `trail!`, `debug!`, `info!`, `success!`, `warning!`,
`error!`, `critical!`) also accepts a format string directly without an explicit
`Logger`, defaulting `{name}` to `module_path!()`:

```rust
loggair::info!("epoch={} val_loss={:.4}", 3, 0.1421);
```

## Configuration and Cargo metadata

Settings resolve in the same presence-based order as Python, adding `Cargo.toml`
immediately above `pyproject.toml`:

1. `Overrides` struct fields (`Some(...)`) passed to `configure_logging()` / `reconfigure()`
2. `LOGGAIR_*` environment variables (empty values count as unset)
3. `./loggair.yaml` or `./loggair.yml`
4. `./Cargo.toml` (`[package.metadata.loggair]`, falling back to `[workspace.metadata.loggair]`)
5. `./pyproject.toml` (`[tool.loggair]`)
6. `$XDG_CONFIG_HOME/loggair/config.yaml` (`~/.config/loggair/config.yaml`)
7. Built-in defaults

```toml
# Cargo.toml
[package.metadata.loggair]
console_level = "DEBUG"
retention = 10
```

```rust
use loggair::{configure_logging, CompressionFormat, Overrides};

configure_logging(Overrides {
    log_dir: Some("./experiment_logs".into()),
    console_level: Some("DEBUG".into()),
    compression: Some(CompressionFormat::Gz),
    ..Default::default()
})?;
```

`module_levels` rules in `loggair.yaml` match both dotted prefixes (`mypkg.io`) and
Rust module paths (`mypkg::io`).

## Experiment context and application sinks

```rust
use serde_json::json;

loggair::set_context([("epoch", json!(3)), ("step", json!(1200))]);
{
    let _guard = loggair::context([("phase", json!("validation"))]);
    loggair::info!("evaluating validation split");
} // entry context snapshot is restored on drop
```

Custom sinks implement `ApplicationSink` and are registered with `add_sink(sink)`
(returning a `SinkId` for `remove_sink`). Application sinks survive every
`configure_logging`, `reconfigure`, `force_no_color`, and signal reload; only
`reset_logging()` clears all sinks.

## Interception (`log` and `tracing`)

When `intercept` is `"full"` (the default), Loggair installs both a `log::Log`
bridge and a `tracing` subscriber (`LoggairLayer`), routing third-party crate
events (`hyper`, `reqwest`, `ureq`, `tokio`, ...) through Loggair's rank filter,
`module_levels`, and sinks. When `intercept` is `"coexist"`, attach `LoggairLayer`
directly to your existing `tracing_subscriber::Registry`.

## Call tracing (`#[track]` and `#[spy]`)

```rust
use loggair::{spy, track, SpyRender};

#[spy]
fn fit(epochs: usize, lr: f64) {
    // Emits at TRAIL (severity 7); costs ~0.5 ns (two atomic loads) when disabled.
}

#[spy]
async fn fetch_batch(batch_id: usize) -> usize {
    batch_id + 1
}
```

- Decorating an `impl MyType { ... }` block traces every non-`_`, non-`const` method
  in place (dropping `self` from the parameter list and attributing each record to
  that method's own `fn` line). Mark individual methods `#[spy(skip)]` /
  `#[track(skip)]` to exclude them.
- Types implementing `SpyRender` render as single-line flow YAML (`{_target_: ResNet, layers: 50}`)
  or an indented block (`#[spy(multiline = true)]`); `Debug` types render via `{:?}`;
  types without `Debug` still compile and render as `<TypeName>`.

## Read-only diagnostic CLI

```bash
cargo run --bin loggair
cargo run --bin loggair -- --json
```

Prints resolved settings, detected distributed rank, and config-file discovery
with `alert_urls` masked (`scheme://****`), without creating directories or rotating
files. Runnable examples live in `rust/loggair/examples/mp_demo.rs` and
`rust/loggair/examples/track_demo.rs`.

## Where it differs from Python

| | Python | Rust |
|---|---|---|
| where an alert goes | apprise, built by `build_apprise` | a transport registered by URL scheme (`register_alert_scheme`); the crate links no notification library |
| what is taken in from other loggers | the standard `logging` module (`InterceptHandler`) and `warnings` (`redirect_warnings`) | the `log` and `tracing` crates' records; a warning is sent with `emit_warning` |
| reading one setting | the public `as_*` readers of `loggair.settings` | `Overrides::from_dynamic_map`, by the setting's `Spec`; no reader is public |
| the settings as a map | `Settings.to_dict()` | `Settings::to_map()` |
| the logging state | the public `LoggingState` | the crate's own, not public |

## Following the Python package

`rust/parity.toml` lists which Rust file follows which Python module or name, and which Python modules have no Rust
file. `aisland parity` reads it and says what changed on either side since the pairs were last accepted: a Python
signature, default or public name, a changed body with its commits, or the Rust file. After bringing a pair together
again, record it with `aisland parity --accept --pair <rust file>` and commit `rust/parity.lock.json` with the
change. A new Rust file gets its pair in the ledger in the same change.
