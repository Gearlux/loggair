# Loggair Mandates

Rules only. The reasons are the records of [`docs/architecture.md`](docs/architecture.md) (cited by record title) and
the modules' docstrings; usage is the [README](README.md) and the guides under `docs/`; open work is
[`TASKS.md`](TASKS.md). Workspace rules are not repeated here.

## What it is

A loguru-backed logging engine for HPC and ML runs: rank-aware sinks, a configuration hierarchy, interception of
stdlib `logging` and `warnings`, call tracing. Package `loggair`, published on PyPI; Python >= 3.12. Entry point:
`loggair` (`loggair.__main__:main`, the read-only diagnostic, also `python -m loggair`). Hard dependencies are `loguru`
and `pyyaml` only; `apprise` is the `[alerts]` extra. A native Rust twin lives in `rust/` (crates `loggair` and
`loggair-macros`, Rust >= 1.80).

## Structure

| module (`loggair/`) | holds |
| --- | --- |
| `settings.py` | `Settings`, `Overrides`, `Spec`, the one resolver `resolve()`, `_resolve_colorize` |
| `core.py` | `LoggingState`, `configure_logging`, `reconfigure`, `reset_logging`, `resolve_settings`, `get_active_config`, the sinks and their filters, `get_logger` (`_DeferredLogger`), `effective_level_no`, lazy enqueue |
| `config.py` | the config-file layers (local `loggair.yaml`, `pyproject.toml`, the XDG `config.yaml`) |
| `discovery.py` | rank detection (`detect_rank`, `_RANK_VARS`), the script name |
| `rotation.py` | startup rotation, retention purges, compression of archives |
| `intercept.py` | `InterceptHandler`, the third-party logger defaults, `warnings` capture |
| `signals.py` | the reload and debug signal handlers |
| `context.py` | the process-wide experiment context |
| `alerts.py` | the alert sink and its delivery worker (apprise) |
| `null_logger.py` | `NullLogger`, what a disabled run gets |
| `track.py` | `@track` / `@spy`, the `TRAIL` level |
| `__main__.py` | the diagnostic |

`rust/Cargo.toml` joins `rust/loggair` (`src/`: `settings`, `config`, `discovery`, `format`, `level`, `error`,
`rotation`, `context`, `alerts`, `signals`, `intercept`, `core`, `track`, `lib`, and the diagnostic `bin/loggair.rs`;
`examples/`; integration suites in `tests/`) and `rust/loggair-macros` (`#[track]` / `#[spy]`).

Docs pages: `configuration.md` (how a setting gets its value, the settings table, levels, `module_levels`, colour,
formats, disabling, runtime changes, `get_active_config`, the diagnostic), `operations.md` (ranks and processes,
worker files, rotation and retention, JSON, experiment context, alerting, interception, teardown, lnav),
`tracing.md` (`@track` / `@spy`), `rust.md` (the Rust crate), `architecture.md`. `loggair.example.yaml` holds every
config key. `examples/` holds `mp_demo.py` and `track_demo.py`.

## Architecture decisions

Each is a record of `docs/architecture.md`, by title.

- Configuration: "`Settings` is the one declaration of the configuration; the docs are pinned to it" · "The
  configuration loader is bespoke; a handler-spec loader was not adopted" · "Runtime control is by signal, never by
  polling".
- Sinks: "Sink level floors are computed, and every rule counts — including inert ones" · "Loggair starts on the
  first message, never on `get_logger()` alone" · "Loggair removes only the sinks it added" · "Rotation: Loggair
  renames at startup, loguru rotates at runtime, and a live log is never purged".
- Tracing: "The `TRAIL` level is severity 7, and it is registered at package import" · "The tracing decorators gate
  themselves instead of relying on `opt(lazy=True)`" · "A trace line locates one place; the caller is named
  separately" · "Rich parameter rendering is an optional, lazily-imported integration" · "Class decoration modifies
  the class in place, and inherited tracing is bounded".
- Rust: "Native Rust implementation under `rust/` shares on-disk and wire contracts".

## Rules

### Sinks and processes

- **Only rank 0 of the main process gets a console sink;** the file sink takes every rank and tags non-zero ones
  `[rank N]` (`tests/test_core.py::test_configure_rank_non_zero`,
  `::test_a_non_zero_mpi_rank_gets_no_console_sink`).
- **The record path never blocks the caller:** the alert sink only enqueues, multi-process file writes go through
  loguru's `enqueue=True`; no network I/O and no per-record lock there. `enqueue` defaults to off.
- **Lazy enqueue:** `enqueue=True` allocates the queue only when a child is about to fork or spawn (an
  `os.register_at_fork` hook plus a one-shot `BaseProcess.__init__` patch); `LOGGAIR_EAGER_ENQUEUE=true` allocates
  it up front (`tests/test_lazy_enqueue.py`).
- **A sink's floor is computed, never a literal `"TRACE"`** (record "Sink level floors are computed…"): the minimum
  of the sink's global level and EVERY `module_levels` override for it, `workers_only` rules included. It lives in
  `file_sink_params`, so the lazy-enqueue re-add keeps it
  (`tests/test_core.py::test_sink_floor_admits_a_workers_only_promotion_in_a_forked_child`).
- **`worker_files=True` gives each non-main writer its own file** (`{name}.rank{N}.log`, `{name}.{procname}.log`,
  both suffixes for a rank's child). Exclusive ownership is what makes rotation safe there: keep the
  `force_owner=True` startup rotation and the runtime rotation. Files are merged when read (`lnav ./logs`); never
  build a merged-write path. Default off (`tests/test_worker_files.py`).
- **Kill-switch:** `get_logger()` returns `NullLogger` when `LOGGAIR_DISABLE_LOGGING` is truthy, or
  `LOGGAIR_DISABLE_MULTIPROCESS_LOGGING` is truthy outside `MainProcess`. The gate sits BEFORE any configuration,
  so a disabled run creates no file, sink or queue. `NullLogger` answers an unforeseen call with a no-op but raises
  `AttributeError` for dunders, so it stays picklable (`tests/test_disable_and_compression.py`).
- **Loggair starts on the FIRST USE of a logger, never on `get_logger()` alone** (record "Loggair starts on the
  first message…"): before configuration `get_logger()` returns `core._DeferredLogger`, which configures on its
  first non-dunder attribute, passes attributes through (the caller calls them, so the frame is the caller's) and
  pickles as `get_logger(name)`. Never configure in `get_logger()`, never wrap the logger's methods
  (`tests/test_deferred_start.py`).
- **A configure or a pivot removes only Loggair's own sinks** (record "Loggair removes only the sinks it added"):
  `LoggingState.console_sink_id`, `file_sink_id`, `alert_sink_id`, and loguru's stderr sink (id 0, only while
  `LOGURU_AUTOINIT` is on), through `core._remove_own_sinks`. A new Loggair sink records its id there; the only bare
  `logger.remove()` is `reset_logging()`'s (`tests/test_application_sinks.py`).
- **`get_logger(name)` applies `name` with `logger.patch(partial(_set_record_name, name))`,** a module-level
  function (a lambda would not pickle for spawn). Never `bind(name=…)`: `bind` writes `extra`, which neither the
  formats nor the filters read (`tests/test_core.py::test_get_logger_name_participates_in_module_levels`).

### Configuration

- **Hierarchy: arguments > `LOGGAIR_*` environment > local `loggair.yaml` > local `pyproject.toml` > XDG
  `config.yaml` > defaults.** Resolve by presence (`is not None`, `key in cfg`), never an `or` chain:
  `rotation_on_startup: false` and `retention: 0` must win. An empty environment variable is unset. Files merge
  SHALLOWLY: a local `module_levels:` replaces the global one
  (`tests/test_core.py::test_yaml_retention_zero_is_honored`).
- **`settings.resolve()` (public face `loggair.resolve_settings()`) is the ONE resolver and stays PURE:** no mkdir,
  rotation, sink, interception, signal or environment write — `configure_logging` does those afterwards — because
  the diagnostic calls it next to live runs (`tests/test_diagnostic.py::test_resolve_settings_is_side_effect_free`,
  `::test_main_reports_without_configuring_or_rotating`).
- **`Settings` is the ONE declaration** (record "`Settings` is the one declaration…"): a settable field's `Spec`
  carries its environment variable, raw default, config-file eligibility and coercion; `Overrides` is the typed
  face of `configure_logging(**overrides)`; `to_dict()` is the `get_active_config()` vocabulary, in field order.
  `alert_urls` is `secret`: never in `to_dict()`, and the diagnostic masks everything after the scheme. A
  resolution `ValueError` is reported with exit 1 (`tests/test_settings.py`).
- **A new setting is ONE `Settings` field plus ONE `Overrides` key, its row in `docs/configuration.md`, its key and
  `Env:` line in `loggair.example.yaml`, and the same in `rust/loggair/src/settings.rs`**
  (`tests/test_settings.py::test_every_setting_is_documented_in_the_example_yaml_and_the_reference`;
  `rust/loggair/tests/test_settings_and_config.rs` pins `DOCUMENTED_SETTINGS` to both files).
- **`get_active_config()` stays JSON-serializable and read-only:** `{"configured": False}` before configuration,
  never a lazy configure. The live flags (`enqueue_active`, `debug_mode_active`) are read from `LoggingState` at
  call time (`tests/test_diagnostic.py::test_resolve_settings_matches_active_config`).
- **`reconfigure(**overrides)` and the signal reload re-apply the last explicit `configure_logging` arguments
  (`LoggingState.last_kwargs`) under the overrides** — else `reconfigure(colorize=False)` re-resolves `log_dir` and
  moves the live log. A setting pinned by an argument is therefore not signal-reloadable
  (`tests/test_core.py::test_reconfigure_preserves_explicit_args`).
- **The config loader (`config.py`) stays bespoke** (record "The configuration loader is bespoke…"); `loguru-config`
  is not adopted.
- **`module_levels` sits at the `file_level` / `console_level` precedence layer:** dotted-prefix keys, the longest
  prefix wins, an unknown sub-key or an invalid level raises `ValueError`. `core._matching_rule` is the one prefix
  loop, shared by the sink filter and `effective_level_no`
  (`tests/test_core.py::test_module_levels_unknown_subkey_raises`).
- **`DEFAULT_CONSOLE_FORMAT` / `DEFAULT_FILE_FORMAT` are public and overridable through the whole hierarchy;** never
  re-hardcode a format in `configure_logging`. Both sink filters stamp `extra["rank_tag"]` unconditionally. A
  format naming a field that does not exist makes loguru print a per-record error and drop the record: the docs say
  so, and formats are not pre-rendered to fail early
  (`tests/test_core.py::test_custom_format_keeps_rank_tag_available`).
- **Rank detection is `discovery.detect_rank()`; `get_rank()` caches it.** The direct-rank variables are
  `discovery._RANK_VARS` — torchrun's `RANK`, SLURM's `SLURM_PROCID`, then the MPI launchers' — followed by the
  `LOCAL_RANK` topology. Never copy the list: a new launcher is one entry there plus a test case
  (`tests/test_discovery.py::test_an_mpi_launcher_rank_is_detected_and_its_variable_named`).
- **The shadow guard at the top of `__main__.py` REMOVES the `sys.path` entry that shadows the package and
  re-imports the real one:** a scoped exception to the no-`sys.path`-hacks rule (removal, diagnostic process
  only). Never copy it into library code
  (`tests/test_diagnostic.py::test_python_dash_m_self_heals_package_shadowing`).

### Rotation and retention

Record: "Rotation: Loggair renames at startup, loguru rotates at runtime, and a live log is never purged".

- **Startup rotation archives `{name}.log` with a timestamp;** only the main rank and process rotates the shared
  file (`tests/test_coverage_gap.py::test_rotate_non_zero_rank`).
- **Runtime rotation is loguru's `rotation=`, passed verbatim to the FILE sink:** never reimplement size or time
  parsing. On the shared file it applies only when `is_main_proc`; with `worker_files` each process rotates its
  own. While it is active, `retention=` and `compression=` go to the sink too
  (`tests/test_core.py::test_runtime_rotation_only_in_main_process`).
- **Retention counts timestamped archives per stem (`_ARCHIVE_RE`, compressed or plain) in BOTH purges** (`_rotate`
  and the startup sweep). `_TIMESTAMP_RE` keeps both naming schemes: startup, and runtime with its `_ffffff`
  suffix.
- **A bare `{name}.log` of another script is NEVER a purge candidate:** in a shared folder it may be a running
  process's live sink (`tests/test_forensics.py::test_sweep_never_deletes_other_scripts_live_logs`).
- **A purge tolerates an archive vanishing before `stat()` or `unlink()`:** skip silently, never warn, still
  enforce `retention` on the rest — the sanctioned try/except exception to check-first
  (`tests/test_disable_and_compression.py::test_purge_tolerates_*`).
- **Startup archives are compressed by `_compress_file` after the rename** (loguru's sink-level `compression=`
  never fires on that path), best-effort: on failure the original is kept. Both purges recognise the suffix
  (`_COMPRESSION_RE`).

### Interception, colour, JSON

- **stdlib `logging` and `warnings` are routed into Loggair.** The `InterceptHandler` frame walk starts at frame 0
  and walks up, never a hardcoded `sys._getframe(N)`
  (`tests/test_intercept.py::test_intercept_emit_called_directly_shallow_stack`).
- **How invasive interception is stays a setting:** `intercept` (`full` | `coexist` | `off`), `intercept_exclude`
  prefixes (hands off entirely, children included) and `capture_warnings`. Never hardcode behaviour that ignores
  them (`tests/test_intercept.py`).
- **The chatty-logger defaults (`_DEFAULT_THIRD_PARTY_LEVELS`) apply at the stdlib layer, but a `module_levels`
  rule touching one of those loggers lifts its gate to `NOTSET`:** never hard-silence a logger the user tuned
  (`tests/test_intercept.py::test_third_party_default_yields_to_module_levels_rule`).
- **Console colour is a tri-state from `settings._resolve_colorize`:** the `colorize=` argument, then a non-empty
  `NO_COLOR`, then `None` (loguru's TTY detection). `NO_COLOR` is the ONLY environment knob — no
  `LOGGAIR_COLORIZE`, no YAML `colorize:` — and the console sink gets the RESOLVED value. A second
  `configure_logging` without `force` is a no-op: colour changes afterwards through `reconfigure(colorize=…)`
  (`tests/test_core.py::test_resolve_colorize_precedence`).
- **A non-interactive consumer (a server, a GUI extension) calls `loggair.force_no_color()` at import,** not a bare
  `os.environ.setdefault`: once the sink exists the variable alone is too late, so it also calls `reconfigure()`
  (`tests/test_core.py::test_force_no_color_reloads_when_already_configured`).
- **JSON output is loguru's `serialize=True` on BOTH sinks, never a hand-rolled `format=`;** it forces console
  `colorize` off, since loguru colorizes before serializing
  (`tests/test_core.py::test_serialize_console_sink_json_without_ansi_even_on_tty`).

### Context, alerts, signals

- **The experiment context (`loggair.context`) is one process-global dict, deliberately not `contextvars`** (a
  saver thread carries the epoch the training thread set). Writers publish a new `(dict, prebuilt tag)` pair under
  the lock; the per-record read (`context_snapshot()`) takes no lock. Never mutate the published dict, lock per
  record or format the tag per record. The filter stamps `extra["context_tag"]` unconditionally and copies fields
  in with `setdefault`, so an explicit `bind()` wins (`tests/test_context.py`).
- **Alerts (`alert_urls` / `alert_level` / `alert_throttle`) go through apprise** (`tests/test_alerts.py`): the
  loguru sink only enqueues and one daemon worker batches and delivers; apprise is imported lazily with a `pip
  install loggair[alerts]` error; no per-platform HTTP code; an invalid URL fails at configure time. A delivery
  failure is logged with `loggair_alert_internal` bound and the alert sink's filter drops it — a failing webhook
  never alerts about itself. `get_active_config()` shows only redacted URLs. `flush()` clears `_wake` after
  draining and the worker holds BEFORE delivering; wait-after-deliver delivers early.
- **The `reload_signal` / `debug_signal` handlers (main process, main thread) only spawn a worker thread
  (`_apply_signal_action`) and return** (record "Runtime control is by signal, never by polling"). Never touch
  loguru in a signal handler: its locks are non-reentrant and the handler can interrupt an in-flight `emit`. The
  thread is stored on `LoggingState.last_signal_thread` so tests `join()` it
  (`tests/test_core.py::test_debug_signal_toggles_debug_mode`).

### Call tracing (`@track` / `@spy`)

Pins (`::name`) are in `tests/test_track.py`.

- **`TRAIL` is severity 7, above `TRACE`, registered when `loggair` is imported** (record "The `TRAIL` level is
  severity 7…"): `__init__.py` imports `loggair.track` for that side effect, so `file_level: TRAIL` resolves.
  `NullLogger` carries it too (`::test_trail_level_is_registered_at_import_with_number_seven`).
- **The wrapper gates on `core.effective_level_no` BEFORE touching loguru, cached against
  `LoggingState.generation`** (record "The tracing decorators gate themselves…"). Never resolve per call, never
  `opt(lazy=True)` (`::test_the_guard_short_circuits_before_rendering_anything`).
- **A trace line locates ONE place** (record "A trace line locates one place…"): `name` / `function` / `line` /
  `file` come from `inspect.unwrap(func)`, and the caller goes in the message via `sys._getframe`, never
  `inspect.stack()` (`::test_the_location_sees_through_another_decorator`).
- **Confluid is optional and lazily imported, never a dependency** (it depends on Loggair; record "Rich parameter
  rendering…"). `@spy` renders configurables, and lists or dicts holding them (`_project`), as their document, else
  `repr`. The dump FORMAT is probed once (`_FLOW_SUPPORTED`), never the version (`CONFLUID_FLOW_FLOOR` is only named
  in the warning). Do not widen it to arbitrary values. Tests touching Confluid use `pytest.importorskip`
  (`::test_an_old_confluid_still_renders_the_document_not_a_repr`).
- **Class decoration modifies the class in place; `inherited=` is opt-in** (record "Class decoration modifies the
  class in place…"):
  - wrappers go on the DECORATED class, never on a base; a name the class defines wins
    (`::test_inherited_never_mutates_the_base_class`);
  - a plain method is a `_TracedMethod` descriptor, so class-level access returns the original (torch decides
    `get_extra_state` by raw identity); keep `functools.wraps`
    (`::test_wrapping_an_inherited_method_does_not_read_as_an_override`,
    `::test_torch_state_dict_survives_inherited_tracing`);
  - `"source"` (`_has_source`) filters the WHOLE MRO and never stops at the first installed base; the
    interpreter's roots come from `sysconfig`, not from path shapes
    (`::test_source_scope_is_a_filter_not_a_stop_at_the_first_installed_base`);
  - decorating an `async` or generator function raises `TypeError`; class decoration skips them with one `DEBUG`
    line; `inherited=` on a function raises (`::test_decorating_an_async_function_raises_with_a_located_message`;
    the last case has no test, `TASKS.md`).

### Python and Rust

- **Both implementations share `loggair.example.yaml`, `docs/configuration.md`, the config files and `LOGGAIR_*`
  variables, the archive file names and the JSON schemas** (record "Native Rust implementation…"). A new setting or
  behaviour lands in both in one change.

### Documentation

- **The README is the quickstart** — install, a first run with its output, how settings resolve, the common-tasks
  table, the document index — near 200 lines. A new behaviour gets a section in the guide that owns it and, when it
  is a common task, one row in the README table; a feature section never grows back into the README.
- **README links into `docs/` are absolute `https://github.com/Gearlux/loggair/blob/main/...` URLs** (the README is
  the PyPI page); links between the guides are relative.
- **User docs (README, `docs/*.md`, the example YAML) name no project that depends on Loggair and no company**
  (aisland rules → "Docs Never Name Dependent Projects"); examples use `mypkg`, `myapp` and generic class names.

### Packaging

- **`py.typed` ships through `[tool.setuptools.package-data]`; `MANIFEST.in` ships `loggair.example.yaml` and
  `CHANGELOG.md` in the sdist.**
- **Metadata is PEP 639:** `license = "PolyForm-Noncommercial-1.0.0"` as a plain SPDX string (build floor
  `setuptools>=77`) and no `License ::` classifier; either one brings the build's deprecation warnings back.
- **A packaging change is validated with `python -m build` (zero deprecation warnings) and `twine check --strict
  dist/*`;** both tools are in the `dev` extra.
- **`.github/workflows/release.yml` is hand-written and never regenerated:** it checks tag == `pyproject.toml`
  version, builds, runs `twine check`, smoke-tests the wheel and publishes by PyPI Trusted Publishing.
- **`confluid.*` stays in `[[tool.mypy.overrides]]` as `ignore_missing_imports`:** this repository's CI runs
  `mypy .` with only Loggair's own extras.

## Standing user rulings

- No config-file watcher: runtime control is by signal (2026-07-04).
- `logprise` was evaluated and rejected for alerting; the reasons are in the `alerts.py` docstring (2026-07-04).
- Distribution and import package are both `loggair` (2026-07-05).
- Loggair starts on the first use of a logger, not on `get_logger()` (2026-10-26).
- Rust sources live under `rust/` inside this repository (2026-12-01).
- Moving `TRAIL`'s number is a product decision: ask the user.

## Working on it

- **Debug a local run from `~/logs`, not `./logs`:** on this workspace's machines `~/.config/loggair/config.yaml`
  sets `log_dir: ~/logs`.
- **Tests mock `HOME` and `XDG_CONFIG_HOME`.** The autouse fixture in `tests/conftest.py` calls the public
  `reset_logging()` — the full teardown: it also restores `warnings.showwarning`, the stdlib root handler and the
  `BaseProcess.__init__` patch — not just `LoggingState.reset()`.
- **Release by tag:** bump `version`, retitle the CHANGELOG's `[Unreleased]` section, then `git tag v<version> &&
  git push origin v<version>`.
- **Rust gates,** run with the Python gates whenever `rust/` or a shared setting or doc changes, from `rust/`:
  `cargo fmt --all -- --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test
  --all-features`, `cargo test`, `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features`, then `cargo run
  --example mp_demo` and `cargo run --example track_demo`.
