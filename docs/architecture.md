# Loggair — Architecture Decisions

Design rationale for mechanisms whose existence or shape is not obvious from the user documentation: *why* something
exists, what was deliberately rejected, and what a change to it would ripple into.

The user-facing surface — how to configure a sink, how to use a decorator, how to register your own extension —
lives in the [README](../README.md) (the quickstart) and the guides beside this file:
[`configuration.md`](configuration.md), [`operations.md`](operations.md) and [`tracing.md`](tracing.md). The
agent-facing rulebook lives in [`AGENTS.md`](../AGENTS.md). This file answers "why is it built this way?"; those
answer "how do I use it?" and "what must I not break?". Records are cited by title.

---

## The `TRAIL` level is severity 7, and it is registered at package import

### Context

Call tracing is the most voluminous output a logging system produces: two records for every call of every decorated
function. It needs a level of its own, so it can be switched on without switching on everything else at `DEBUG`.

When the level is registered is constrained. `resolve_settings()` turns configured level names into numbers through
`logger.level(name).no`, so a config file carrying `file_level: TRAIL` fails at configure time if nothing has
registered the level:

```
ValueError: Level 'TRAIL' does not exist
```

Configuration must not depend on whether the user happened to import a particular submodule first.

### Decision

- `TRAIL` is severity **7**, between `TRACE` (5) and `DEBUG` (10). A sink at `TRACE` therefore shows call tracing
  too: `TRACE` is the "everything" level, and call tracing belongs under it.
- Rejected: a number below `TRACE`, so that a run at `TRACE` stays free of call tracing. It would work — the sink
  floors are computed, so a sub-`TRACE` level reaches a sink (record "Sink level floors are computed…") — which
  makes the placement a choice, not a constraint. Moving the number is a product decision (user ruling: ask the user).
- `loggair/track.py` registers the level at module scope (`_register_trail`), and `loggair/__init__.py` imports that
  module for the side effect as much as for the exports. Registration is look-up-then-register, because
  re-registering an existing level raises.
- `NullLogger._LEVELS` carries the same number, so the kill-switch path answers `level("TRAIL").no` consistently.

### Consequences

- `console_level`, `LOGGAIR_FILE_LEVEL`, `module_levels` and the diagnostic resolve `TRAIL` through the same code
  path as every built-in level.
- Importing `loggair` imports `loggair.track`, which imports `yaml` — a hard dependency already — and nothing else
  beyond loguru at module scope.

### Example

```python
import loggair                       # TRAIL is registered here
loggair.configure_logging(console_level="TRAIL")
```

```yaml
module_levels:
  mypkg.io:
    file: TRAIL          # trace one module, to the file sink only
```

### What you may change

The colour. Whether more levels are registered alongside it. The severity number, including below `TRACE`, with the
user. What you may not change is the registration happening at package import.

---

## The tracing decorators gate themselves instead of relying on `opt(lazy=True)`

### Context

The standard loguru recipe for a tracing decorator wraps the call in `logger.opt(lazy=True)` and passes callables for
anything expensive, on the understanding that loguru will not invoke them unless the level is enabled. That is wrong:
loguru evaluates lazy arguments *after* the `min_level` check the record has already passed, so they run for every
record a filter goes on to drop. Measured: a `lazy=` callable ran on 50 000 of 50 000 calls while both sinks
discarded every record.

Computed sink floors (record "Sink level floors are computed…") restore loguru's early-out but do not finish the
job: **the floor is per-sink, and a decorator's question is per-logger**. A floor must admit the lowest threshold any
`module_levels` rule can impose on that sink. With `file_level: INFO` and a rule promoting `pkg.a` to `DEBUG`, the
file floor is 10, and a `DEBUG` from `pkg.b` clears it and is built in full before the filter discards it at that
logger's real threshold of 20: 3.37 µs.

Measured on a decorated no-op function with `TRAIL` not enabled:

| | per call |
| --- | --- |
| undecorated call | 0.027 µs |
| decorated, entering loguru per call | 0.687 µs (two entries: enter and leave) |
| decorated, gating on `effective_level_no` | 0.085 µs |

That 8× is the difference between "you may leave `@track` on your hot path" and "you may not".

### Decision

`core.effective_level_no(name)` returns the lowest level number that can still reach *any* sink for a logger. It
applies the `module_levels` rules through `_matching_rule`, the one prefix loop the sink filters also call, so the
advertised threshold cannot drift from the one records are gated on. Each wrapper caches that number and compares
against it before touching loguru:

```python
if generation != LoggingState.generation:
    log = get_logger().patch(stamp)          # first: it may configure, which bumps the generation
    threshold = effective_level_no(module)
    generation = LoggingState.generation
if level_no < threshold:
    return func(*args, **kwargs)
```

`LoggingState.generation` is an integer bumped by every configure, reconfigure and reset, so a
`reconfigure(console_level="TRAIL")` switches live decorated functions on without a per-call resolution.

`effective_level_no` is public, because any caller with an expensive log payload has the same problem
([`tracing.md`](tracing.md#gating-your-own-expensive-logging)).

### Consequences

- A switched-off decorator costs roughly one extra function call.
- The threshold is a *snapshot*, refreshed on generation change, not on every record. A mechanism that changed a
  threshold without touching the generation would go unnoticed by the guard.
- `effective_level_no` counts the alert sink when the live dispatcher exists.
- It is read-only and never triggers the lazy configuration: an unconfigured Loggair has no sinks, so it answers
  `NOTHING_REACHABLE` and the decorator stays inert while nothing has configured.

### Example

```python
from loguru import logger
from loggair import effective_level_no

if logger.level("TRACE").no >= effective_level_no(__name__):
    logger.trace("tensor stats: {}", expensive_summary(batch))
```

### What you may change

The caching strategy, as long as a `reconfigure` still takes effect. The set of sinks considered. What you may not
remove is the guard itself: with the sink floors computed it is still worth 8×, because per-sink and per-logger are
different questions. Pin: `tests/test_track.py::test_the_guard_short_circuits_before_rendering_anything`.

---

## Sink level floors are computed, and every rule counts — including inert ones

### Context

Loggair gates levels in `_make_sink_filter`, not at the loguru handler, because a `module_levels` rule must be able
to *lower* a threshold for one logger as well as raise it, and a handler's own `level=` can only raise. The obvious
way to let the filter decide everything is a floor pinned open, `level="TRACE"`. Its cost: loguru's one cheap
early-out is keyed to that floor:

```python
if level_no < core.min_level:      # loguru/_logger.py, Logger._log
    return
```

`core.min_level` is the minimum across handlers. Pinned to 5, no record takes that branch: every `logger.debug()` in
a process configured at `INFO` builds its full record — frame inspection, timestamp, the record dict, argument
formatting — and the filter throws it away. Measured: **3.4 µs** per discarded call.

### Decision

Each sink's floor is the lowest threshold its own filter can ever apply:

```python
def _sink_floor(sink, global_no, rules):
    thresholds = [global_no]
    for rule in rules:
        override = rule.console_no if sink == "console" else rule.file_no
        if override is not None:
            thresholds.append(override)
    return min(thresholds)
```

By construction no record the filter would have accepted is dropped before reaching it, so the filter stays the
authority on every decision. Measured with the computed floor: **0.10 µs** for the same discarded call.

Two narrowings look free and are not:

- **Using the global level alone** kills every promoted record: a rule setting `file: DEBUG` under a global `ERROR`
  stops working.
- **Skipping `workers_only` rules**, because they cannot match in the configuring process, kills promoted records in
  *forked* children, which inherit the parent's handler objects and therefore this floor. The child's records
  vanish, and that variant passed the whole test suite, 251 of 251, before a test was written for it.

### Consequences

- A level below `TRACE` reaches a sink, which is why `TRAIL`'s number is a choice (record "The `TRAIL` level is
  severity 7…").
- The floor lives inside `file_sink_params`, so the lazy-enqueue re-add in `_upgrade_to_enqueue` carries it
  unchanged. It is recomputed wherever sinks are rebuilt: `configure_logging`, `reconfigure` and both runtime
  signals, which all go through `core._configure`.
- It does **not** replace `effective_level_no`: this floor is per-sink, that function is per-logger (record "The
  tracing decorators gate themselves…").
- A sink the application adds at a lower level still lowers `core.min_level` for the process; Loggair's own sinks
  then reject at their own handler level.

### Example

```yaml
file_level: "ERROR"
module_levels:
  "pkg.a":
    file: DEBUG
    workers_only: true
```

| | floor | `pkg.a` DEBUG in main | `pkg.a` DEBUG in a forked child |
| --- | --- | --- | --- |
| every rule counted (shipped) | 10 | dropped (correct) | **in the log** (correct) |
| `workers_only` skipped | 40 | dropped | **dropped** — wrong, and silent |

### What you may change

The set of sinks the floor is computed for, if a sink is added. What you may not do is narrow which rules contribute
to it without re-reading the table above. Pin:
`tests/test_core.py::test_sink_floor_admits_a_workers_only_promotion_in_a_forked_child`.

---

## A trace line locates one place; the caller is named separately

### Context

A tracing decorator has two locations to report — where the traced function is defined, and who called it — and
loguru's record has room for one. Carrying both in the same three fields (`name` patched to the decorated function's
module so `module_levels` rules select it, `function` and `line` from the caller's frame through `opt(depth=1)`)
produced, on a real trainer:

```
mypkg.trainer:_construct:1164 | → Trainer.__init__(...)
```

`mypkg/trainer.py` is 159 lines long, and `_construct` is in a configuration framework's `engine.py`. The reference
cannot be opened, and nothing in the line says it is a composite of two files.

### Decision

- All four location fields — `name`, `function`, `line`, `file` — are stamped from the decorated function
  (`_stamp_site`).
- The caller is appended to the **message** as `[from module:function:line]`, where it is labelled and cannot be
  mistaken for the record's own location. Only the entry line carries it; on exit it would be noise.
- The caller's frame comes from `sys._getframe`, not `inspect.stack()`. Measured: 0.097 µs against 128 µs, on a path
  that runs for every traced call.
- The location is read from `inspect.unwrap(func)`, not from `func`. Another decorator applied underneath supplies
  its own `__code__` while `functools.wraps` copies `__module__` across, which recreates the same mismatch one layer
  down: with a validation wrapper beneath `@spy`, the trace claimed line 454 of a 160-line file.

### Consequences

- `module_levels` targeting works, because the name field is the decorated function's module.
- Entry lines are about 25 characters longer.
- `record["file"]` is a small duck-typed object (`_File`) exposing `.name` and `.path`; loguru's `RecordFile` is
  private, and both `{file}` and `{file.path}` render from the stand-in.

### Example

```
mypkg.trainer:build:2 | → build(model='resnet', epochs=3) [from engine:_construct:3]
mypkg.trainer:build:2 | ← build (1.4 ms)
```

Every location in a real 176-record trace was checked against its source file: all 13 distinct ones resolved to the
exact `def` line of the function they name.

### What you may change

The suffix format, and whether the exit line repeats it. What you may not do is merge the two locations back into one
field triple, or read the code object from a function without unwrapping it first. Pin:
`tests/test_track.py::test_the_location_sees_through_another_decorator`.

---

## Rich parameter rendering is an optional, lazily-imported integration

### Context

`@spy` logs what a function was called with. For a plain value, `repr` is the right answer. For an object assembled
by a configuration framework, `repr` gives a memory address, while the interesting fact is how the object was
*configured*: which model, how many layers, which weights.

[Confluid](https://pypi.org/project/confluid/) can answer that: `dump(obj)` returns the document an object
reconstructs from. But it depends on Loggair, and Loggair is published standalone, so a module-level import would be
an import cycle and a hard dependency on a package Loggair's own CI does not install.

Handing it every value would also be wrong. Measured: `dump` costs about 116 µs against 0.3 µs for `repr`, and its
dumper emits a `logger.warning` for any type it cannot spell back into a document — true about configuration
round-tripping, meaningless in a call trace.

### Decision

- **The import is local** to the rendering function (`_confluid_document`), and its failure is a plain fallback to
  `repr`, not an error.
- **Only configurables take that path**: an object carrying the marker attribute `__confluid_configurable__`, or a
  list, tuple or dict holding one (`_project`, which replaces everything else in the container by its `repr` before
  the dump, so the dumper never reaches its warning). Every other value is `repr`.
- **Values render complete by default**, bounded only by an explicit `cap`: a trace that quietly elides the one
  argument you were chasing has failed at its only job.
- **One line by default**: the emitted document is re-read as YAML and re-emitted in flow style. `multiline=True`
  gives the indented block.
- **The dump format is probed, not the version.** The re-read works only on plain YAML; a Confluid older than 0.3.0
  emits `!class:X()` scalar tags, which `yaml.safe_load` refuses, and Loggair declares no Confluid dependency, so it
  has no floor to enforce. The round trip is attempted once and the answer remembered (`_FLOW_SUPPORTED`). A version
  comparison was rejected: a fork, a backport or a git install can carry the fix while its metadata says otherwise,
  and a check that contradicts `pip show` is worse than none.
- **The fallback for an old Confluid is the block document, not `repr`**: the degradation costs the line, never the
  class name or the values. One warning per process states what was observed and both versions (the installed one
  and `CONFLUID_FLOW_FLOOR`); it does not order an upgrade that may not apply.

### Consequences

- Loggair's dependencies stay loguru and PyYAML. A user who installs nothing extra gets a complete trace.
- Tests covering this path use `pytest.importorskip`, because the framework is absent from Loggair's own CI.
- Widening the integration to arbitrary values would bring back both the cost and the spurious warnings.

### Example

```
→ train(model={_target_: ResNet, layers: 50, pretrained: true}, epochs=7)   # framework installed
→ train(model=<myapp.ResNet object at 0x10883dd00>, epochs=7)               # without it
```

### What you may change

Which marker selects the rich path, and the flow and block rendering. What must not change is the laziness of the
import and the fallback: a hard dependency here is a dependency cycle. Nor may the version become the decision. Pin:
`tests/test_track.py::test_an_old_confluid_still_renders_the_document_not_a_repr`.

---

## Class decoration modifies the class in place, and inherited tracing is bounded

### Context

`@track` and `@spy` accept a class. The obvious implementations — a subclass with overridden methods, or a wrapper
object — break what classes routinely carry: a configuration framework registers a class under its identity,
pickling a spawn-started worker's objects needs the class at its original dotted path, and `isinstance` checks
against the original name must keep working.

Which methods to trace is the second question. The class's own methods alone are too few, and every inherited one
too many. Measured on a Lightning trainer class, which defines **1** traceable method and inherits **167**:

| | traceable methods |
| --- | --- |
| the class itself | 1 |
| its own workspace's bases (three projects checked out beside it) | 31 |
| `pytorch_lightning` + mixins | 92 |
| `torch.nn.Module` | 44 |

Tracing the bottom two groups means a log line on `nn.Module.forward` for every batch. What matters is not *how far
up the MRO* a base sits but *whose code it is*: the useful bases are the ones checked out beside the decorated
class, the rest are installed packages.

### Decision

- **In place.** The decorator rebinds the traced methods as attributes of the same class object and returns that
  object. Static- and classmethods are unwrapped, traced, and re-wrapped in the same descriptor kind. Traced names
  are the public ones plus `__init__` and `__call__` (`_WRAPPED_DUNDERS`).
- **Properties are skipped.** Reading one to decide anything would fire its getter, and derived state behind a
  property is what a logging decision must not evaluate.
- **Async and generator methods are skipped** with a single `DEBUG` line naming them. Decorating such a function
  *directly* raises `TypeError`, because the user named that one function: a synchronous wrapper would time only the
  call that creates the coroutine or generator and report a confident `0.0 ms` exit for work that has not started.
  A plausible lie in a debugging tool is worse than a refusal.
- **Inherited tracing is opt-in and bounded by a scope over the whole MRO**
  ([`tracing.md`](tracing.md#tracing-inherited-methods)):

  | `inherited=` | selects | on that trainer |
  | --- | --- | --- |
  | `False` / `"own"` | nothing inherited | 1 |
  | `"package"` | bases sharing the decorated class's top-level package | 6 |
  | `"source"` | bases whose module is not interpreter-owned | 32 |
  | `True` / `"all"` | every base except `object` | 168 |

  plus a base class as an **inclusive MRO boundary** and a callable as a predicate, for cases the named scopes judge
  wrongly.
- **`"source"` asks whether there is a file to read** (`_has_source`), the only question that survives a machine
  change. A module is interpreter-owned when its `__file__` sits under `sysconfig`'s `purelib` / `platlib` /
  `stdlib` / `platstdlib`, `sys.prefix` or `sys.base_prefix`; no `__file__` at all (builtins, C extensions) is never
  source. The roots come from `sysconfig`, not from matching path shapes, because the common layout puts the venv
  *inside* the source tree: `~/project/.venv/lib/python3.13/site-packages` is nested under the very root it must be
  distinguished from.
- **A scope filters the entire MRO; it never stops at the first installed base.** Linearization interleaves: that
  trainer's MRO runs a source mixin, stdlib `ABC`, a source base, then the installed `LightningModule`. A walk that
  halts at the first installed class stops at `ABC` and never reaches the source base behind it. Measured on four
  real trainers the two readings gave identical counts, because the class after `ABC` had no traceable methods: the
  filter is a structural guard, free to keep and invisible to catch later.
- **Wrappers are installed on the decorated class**, shadowing the inherited name, never on the base. Writing to the
  base would trace every subclass in the process; for an `nn.Module` base that is every model. A name the class
  defines itself always wins, because the override is what runs.
- **A plain method is installed as a descriptor, `_TracedMethod`**, not as a bare function. Libraries decide "did
  the user implement this?" two ways. The `__code__` style unwraps `functools.wraps` and is satisfied by a wrapper.
  The raw-identity style is not:

  ```python
  # torch/nn/modules/module.py:2166 — and again at 2510 for set_extra_state
  if getattr(self.__class__, "get_extra_state", Module.get_extra_state) is not Module.get_extra_state:
      destination[extra_state_key] = self.get_extra_state()
  ```

  A wrapper under that name makes torch conclude the model implements `get_extra_state`, call it, and hit the base's
  deliberate `RuntimeError`: `state_dict()` dies at the first checkpoint save, caused by nothing but switching
  tracing on. So `_TracedMethod.__get__` returns the original on class access and the bound wrapper on instance
  access. The identity check sees what it would have seen undecorated, instance calls are traced, and a genuine
  override still reads as one. The price: `Cls.method(obj)` runs untraced — a missing trace line against a lost run.

### Consequences

- `SomeClass is decorated_SomeClass`: registration, pickling and `isinstance` are unaffected.
- Decoration is not reversible; the original functions are reachable only through each wrapper's `__wrapped__`.
- A method added to the class after decoration is not traced.
- `inherited=` on a plain function raises `TypeError`: a function has no bases, and silently accepting the argument
  would leave the author expecting traces that never come.
- Tracing depth follows the install layout: a sibling project installed non-editably moves into site-packages, and
  `"source"` stops reaching it. Defensible — the source is gone.
- Decorating a class that is itself installed, with `"source"`, traces only its own methods. The other reading,
  "same root as the decorated class", would trace all of `torch` from a `torch` subclass.
- Measured on that trainer: `inherited=TrainerBase` (its own project's base class) took one run from 2 trace records
  to 176, covering `fit`, `training_step`, `validation_step`, the epoch hooks and `configure_optimizers`, with
  Lightning and torch untouched.

### Example

```python
@spy
class Pipeline:
    def __init__(self, source, batch_size=32): ...
    def run(self, limit=0): ...
    def _prepare(self): ...          # private: not traced
    @property
    def size(self): ...              # property: not traced, getter never fired


@spy(inherited="source")             # + every base you have the source for
class Trainer(TrainerBase): ...
```

```
→ Pipeline.__init__(source='/data/train', batch_size=64)
→ Pipeline.run(limit=100)
```

### What you may change

Which names are in scope (`_WRAPPED_DUNDERS`). The spelling of the `inherited=` bound. What you may not change: the
in-place mutation without checking what depends on class identity, wrappers landing on the decorated class and never
on the base, the descriptor, and the scope being a filter. Pins, in `tests/test_track.py`:
- `::test_inherited_never_mutates_the_base_class`
- `::test_wrapping_an_inherited_method_does_not_read_as_an_override`
- `::test_torch_state_dict_survives_inherited_tracing`
- `::test_source_scope_is_a_filter_not_a_stop_at_the_first_installed_base`

---

## Rotation: Loggair renames at startup, loguru rotates at runtime, and a live log is never purged

### Context

Three requirements pull on one log directory.

1. Every run gets a fresh file, so a log maps one-to-one onto an experiment. That is a *startup* event, once per run
   and not once per process.
2. A service that never restarts must still bound its file. That is a *runtime* event.
3. The directory is shared. A centralized `~/logs` holds the live `{name}.log` of every concurrently running script,
   and several processes of one run write the same file.

Loguru ships runtime rotation (`rotation=`, with `retention=` and `compression=` applied at rotation time) but no
startup rotation. A rename that races several writers splits their streams, because each keeps writing to the inode
it already holds.

### Decision

- **Startup rotation is Loggair's own.** `_rotate` renames `{name}.log` to `{name}.{timestamp}.log`, compresses it if
  asked, and prunes archives. For the shared file only the main process of rank 0 runs it. Loguru's sink-level
  `compression=` never fires on a rename Loggair made itself, so `_compress_file` does the compression, best-effort:
  on any failure it warns, removes a partial archive and keeps the original, so a rotated log is never lost.
- **Runtime rotation is loguru's.** The `rotation` value goes verbatim to `rotation=` on the file sink. Loguru
  validates it at `add()`, so a bad value fails at configure time and Loggair never parses sizes or times.
  `retention=` and `compression=` go in the same call, so a process that never restarts still prunes and compresses.
- **One rotator per file.** On the shared file, runtime rotation is applied only in the main process of rank 0. A
  spawn-started child that re-adds its own sink keeps its descriptor and keeps writing into the archive (a
  documented caveat); fork-inherited children write through the enqueue queue and are safe. With `worker_files=True`
  each process owns its file exclusively, so each rotates its own, at startup (`_rotate(..., force_owner=True)`) and
  at runtime.
- **Retention is per stem and counts archives only.** Both purges (`_rotate` and the startup sweep in
  `core._configure`) match timestamped archives: `{stem}.{timestamp}.log` with an optional `.gz`/`.zip`
  (`_ARCHIVE_RE` in the sweep). `_TIMESTAMP_RE` accepts both naming schemes, the startup `YYYY-MM-DD_HH-MM-SS` and
  loguru's runtime form with a `_ffffff` microseconds suffix. The sweep also prunes stems left by earlier runs under
  other script names.
- **A bare `{name}.log` is never a purge candidate.** In a shared directory it may be the live sink of another
  running process; unlinking it discards that run's output while loguru keeps writing to the unlinked inode.
- **A purge tolerates candidates vanishing.** Another process may purge the same stem concurrently, so a candidate
  can disappear between the directory listing and the `stat()`/`unlink()`. No pre-check can close that race, which
  makes it the sanctioned try/except exception to checking first: skip the vanished file silently, never warn, still
  enforce `retention` on the survivors.

### Consequences

- A shared directory can hold any mix of startup and runtime archives of one stem, compressed or not, and one
  `retention` count governs them all.
- Another script's live log survives any number of this script's startups.
- Compression has one vocabulary, a closed `Literal["gz", "zip"]`. The validation set, the archive suffix and the
  purge regex all derive from it, so a new format is one edit.
- The spawn-child caveat has one fix: `worker_files`.

### Example

```yaml
log_dir: ~/logs
rotation: "100 MB"
retention: 5
compression: gz
worker_files: true
```

After a few days of a DDP run, the log directory holds:

```
train.log                                   # main process, live
train.2026-10-01_09-00-02.log.gz            # startup archive: Loggair renamed and compressed it
train.2026-10-01_14-31-07_381204.log.gz     # runtime archive: loguru, microseconds suffix
train.rank2.log                             # rank 2's own live file
other_script.log                            # another script's live sink: never a candidate
```

### What you may change

The default `retention`, the set of compression formats (edit the `Literal`), and the archive naming as long as
`_ARCHIVE_RE` still recognises both schemes. Do not pass the sweep a bare `{name}.log`, apply runtime rotation to a
file several processes share, or reimplement loguru's size and time parsing. Pins:
- `tests/test_forensics.py::test_sweep_never_deletes_other_scripts_live_logs`
- `tests/test_disable_and_compression.py::test_purge_tolerates_candidate_vanishing_before_stat`
- `tests/test_core.py::test_runtime_rotation_only_in_main_process`
- `tests/test_worker_files.py::test_worker_runtime_rotation_of_owned_file`

---

## Runtime control is by signal, never by polling

### Context

A multi-week training job or a long-lived service needs its verbosity changed without a restart: raise to `DEBUG` to
diagnose an anomaly, or pick up an edited `loggair.yaml`. Three mechanisms could do it: a thread that polls the
config file, a POSIX signal, or a programmatic `reconfigure()` call.

A signal handler is where this goes wrong. Python runs it on the main thread at an arbitrary bytecode boundary.
Loguru's handler and core locks are plain non-reentrant `threading.Lock`s, so a `logger.remove()` or `logger.add()`
from a handler that interrupted an in-flight `emit` finds the lock held by its own thread and deadlocks.

### Decision

`reload_signal` and `debug_signal` are opt-in settings. Their handlers do one thing: start a daemon thread
(`_apply_signal_action`) and return, so the work waits for the lock like any other thread. The thread is stored on
`LoggingState.last_signal_thread`, which tests `join()` instead of sleeping. Handlers are installed in the main
process and main thread only.

Config-file polling was rejected (user ruling: no config-file watcher). A watcher thread in every process breaks the
zero-overhead principle for a feature most runs never use, and `reload_signal` already covers the edit-then-apply
workflow.

### Consequences

- A reload re-applies the arguments of the original `configure_logging` call (`LoggingState.last_kwargs`) under any
  overrides, so it only picks up changes for settings that came from env vars or config files. A setting pinned by
  an argument is not signal-reloadable.
- The debug toggle snapshots `last_kwargs` before raising both sinks to `DEBUG` and restores the snapshot when
  toggled off.
- `reconfigure()` is the signal-free route to the same reload.

### Example

```yaml
# loggair.yaml
reload_signal: SIGUSR1   # re-resolve env + config files, reload the sinks
debug_signal: SIGUSR2    # toggle DEBUG on both sinks
```

```
kill -USR2 <pid>    # DEBUG on
kill -USR2 <pid>    # DEBUG off, the previous levels restored
```

```python
def _handler(signum, frame):
    t = threading.Thread(target=_apply_signal_action, args=(mode,), daemon=True)
    LoggingState.last_signal_thread = t   # tests join() it
    t.start()                             # nothing else: no logger.remove()/add() here
```

### What you may change

Which signals exist and their names. Do not call into loguru from a handler, and do not add a polling watcher without
first changing the zero-overhead requirement. Pins:
- `tests/test_core.py::test_debug_signal_toggles_debug_mode`
- `tests/test_core.py::test_reload_signal_applies_edited_config`
- `tests/test_core.py::test_reconfigure_preserves_explicit_args`

---

## The configuration loader is bespoke; a handler-spec loader was not adopted

### Context

Loguru has a small third-party loader, `loguru-config`, that maps a config file directly onto `logger.configure()`:
the user declares raw sinks. The evaluated version — its single release, 2023-07, about 545 lines — had no
resolution hierarchy: one file, no env vars, no `pyproject.toml` table, no XDG fallback.

Loggair's keys (`log_dir`, `script_name`, `rotation_on_startup`, `retention`, `compression`, `module_levels`,
`enqueue`, `serialize`) are not sinks. They are policies that Loggair compiles into sinks, filters, rotation and
pivot behavior and lazy enqueue.

### Decision

`loggair/config.py` stays: under 60 lines that find four locations (`loggair.yaml` or `loggair.yml`,
`pyproject.toml` under `[tool.loggair]`, the XDG `config.yaml`) and merge them shallowly. `settings.resolve()` then
layers function arguments and `LOGGAIR_*` env vars on top (record "`Settings` is the one declaration…").

### Consequences

- Raw handler specs would bypass rank-zero filtering, rank tags, `module_levels`, startup rotation and the colorize
  tri-state entirely.
- The shallow merge is documented behavior, not a bug: a local `module_levels:` replaces the global one wholesale.
- There is no second loader to keep in step with loguru's handler schema.

### Example

Measured with `~/.config/loggair/config.yaml` holding `retention: 3` and `module_levels: {pkg.a: {file: DEBUG}}`, a
local `loggair.yaml` holding `module_levels: {pkg.b: {file: DEBUG}}`, and no env vars:

```
resolve_settings().retention       -> 3                              # from the global file
resolve_settings().module_levels   -> {'pkg.b': {'file': 'DEBUG'}}   # pkg.a replaced
```

With `LOGGAIR_RETENTION=7` in the environment, `retention` is `7` and `module_levels` is unchanged.

### What you may change

The set of config locations, and the merge if the shallow rule is reconsidered with the user. Do not hand sink
definitions to a config file, and do not add a second precedence rule to the hierarchy. Pins:
- `tests/test_config.py`
- `tests/test_core.py::test_configure_env_overrides_file`
- `tests/test_core.py::test_configure_args_overrides_env`

---

## `Settings` is the one declaration of the configuration; the docs are pinned to it

### Context

A setting spelled in many places — the resolver's signature, its per-key resolve line, its return dict, the
`configure_logging` signature, the pass-through call, the dict kept for reloads, a docstring, the example YAML, the
reference table — fails silently when one place is forgotten. A setting missing from the return dict vanishes from
`get_active_config()` and the diagnostic; one missing from the reload dict stops being reloadable by
`reconfigure()` and the signals. `core.py` had nine such places per setting. The shape invited the defect; one
declaration removes it.

### Decision

- **`loggair/settings.py` holds a frozen, keyword-only dataclass `Settings`**: one field per public key of the
  resolved configuration, in the public mapping's order.
- **A settable field's metadata carries its `Spec`**: the `LOGGAIR_*` variable, whether config files may set it, the
  raw default, and the coercion applied to a value from any source (`as_int`, `as_level`, `as_csv_list`, …).
- **`resolve()` walks the fields** — by presence: override, then env, then files, then default — then computes the
  derived values (`script_name`, `log_file`, `module_levels`, `is_main_process`, `rank`) and returns a `Compiled`:
  the public `Settings` plus the internals `configure_logging` needs (paths, parsed rules, level numbers).
- **`alert_urls` is a `secret` field**: reachable in-process, dropped by `Settings.to_dict()`, so no diagnostics
  payload can carry a token by accident.
- **`Overrides` is a `TypedDict(total=False)`** naming what may be passed. `configure_logging(*, force=False,
  **overrides: Unpack[Overrides])`, `reconfigure(**overrides)` and `resolve_settings(**overrides)` take it,
  keyword-only. An unknown key is refused by name before any side effect.
- **Two pins hold the shape**, in `tests/test_settings.py`: `Overrides` and the settable `Settings` fields are the
  same set, and every setting with a `Spec` appears as a key and an `Env:` line in `loggair.example.yaml` and as a
  row in `docs/configuration.md`. Adding a setting without its documentation fails there.

### Consequences

- A new setting is one `Settings` field plus one `Overrides` key, then the two documents the pin demands.
  `get_active_config()`, the diagnostic and the reload path pick it up without an edit.
- `resolve_settings()` returns a `Settings`, not a dict; `to_dict()` is the mapping `get_active_config()` and
  `python -m loggair --json` print, in field order.
- Validation runs in field order: with two invalid values in one configuration, the first field's error is the one
  reported.
- `Settings` has no defaults: it is a resolved object, constructed only by `resolve()`. The raw defaults live in
  each field's `Spec` and are what the documentation pin checks.
- `signals.py` and `reconfigure()` forward a plain mapping to `core._configure`; only the public entry points carry
  the `Overrides` type.

### Example

```python
# loggair/settings.py
@dataclass(frozen=True, kw_only=True)
class Settings:
    retention: int = field(metadata=spec(5, env="LOGGAIR_RETENTION", coerce=as_int))
    ...

# a caller
import loggair
s = loggair.resolve_settings(retention=0)       # presence wins: 0 stays 0
s.retention                                      # 0
s.to_dict()["retention"]                         # 0, in the mapping the diagnostic prints
loggair.configure_logging(retentoin=3)
# TypeError: loggair: unknown setting 'retentoin'; valid settings are log_dir, script_name, ...
```

### What you may change

The coercions, the field order (the public order follows it — change the golden list in `tests/test_settings.py`
deliberately), and which fields are derived. Do not give `Settings` defaults, do not spell a setting outside the
dataclass and `Overrides`, and do not let `to_dict()` emit a `secret` field.

---

## Loggair starts on the first message, never on `get_logger()` alone

### Context

Libraries call `get_logger()` at module scope. A `get_logger()` that configures Loggair starts it in any program
that imports such a library: a service manager listing the services its projects bring printed
`Loggair initialized: <script>.log` on every command, created that log file, installed signal handlers and took over
the stdlib's logging — in a program that never logged through Loggair. It also made a program's own
`configure_logging(log_dir=...)` after its imports a no-op.

### Decision

Before configuration `get_logger()` returns a stand-in, `core._DeferredLogger` (user ruling: start on the first use
of a logger). Its first attribute access (a message, `bind`, `opt`, …) configures Loggair, and it then passes every
attribute to the logger it stands for. The attribute is handed back to the caller, which calls it itself, so
loguru's frame is the caller's. A dunder probe starts nothing; the stand-in pickles as the `get_logger` call that
made it. Once Loggair is configured, `get_logger()` returns the logger itself.

### Consequences

- Importing a library prints and writes nothing; the first message does.
- The stdlib's `logging` and `warnings` are intercepted from the first message, not from the first import.
- A `configure_logging(...)` between the imports and the first message is applied.

### Example

```python
from loggair import get_logger

logger = get_logger(__name__)   # nothing configured, nothing printed
logger.info("hello")            # "Loggair initialized: app.log", then "hello"
```

### What you may change

What counts as the first use (any non-dunder attribute). Never: configure on `get_logger()`, or wrap the logger's
methods (the caller's frame would be lost). Pin: `tests/test_deferred_start.py`.

---

## Loggair removes only the sinks it added

### Context

loguru's `logger` is one object shared by everything in the process. `logger.remove()` with no id deletes every
sink, not only Loggair's: a test catching a warning with `logger.add(...)`, or a host showing the log in a panel,
stops receiving records without a word. Loggair starts on the first message (record "Loggair starts on the first
message…"), so a bare remove at configure would delete every sink added between the imports and the first message,
and every sink in place at a `reconfigure()`, a `force_no_color()`, the reload signal or a move to a new `log_dir`.

### Decision

Loggair keeps the id of every sink it adds (`LoggingState.console_sink_id`, `file_sink_id`, `alert_sink_id`). A
configure or a pivot removes those ids and loguru's own stderr sink through `core._remove_own_sinks`, never anything
else. loguru's own sink is id 0, the first id loguru hands out, added when loguru is imported while
`LOGURU_AUTOINIT` is on (the default). With it off there is no such sink, id 0 is the application's first own sink,
and Loggair leaves it alone. `reset_logging()` keeps its bare `logger.remove()`: removing every sink is its
documented job.

### Consequences

- A sink the application added receives every record through every configure.
- A message prints once: loguru's own stderr sink is replaced by Loggair's console sink.
- An application that replaced loguru's stderr sink with its own before Loggair started has both on the console.

### Example

```python
from loguru import logger
from loggair import get_logger

log = get_logger("mylib")              # a library asks for its logger at import
caught = []
logger.add(caught.append, level="WARNING")
log.warning("the first message")       # Loggair starts here; `caught` receives the message
```

### What you may change

Which sinks Loggair adds: a new one records its id in `LoggingState` and `_remove_own_sinks` removes it. Never a bare
`logger.remove()` outside `reset_logging()`, and never remove id 0 while `LOGURU_AUTOINIT` is off. Pin:
`tests/test_application_sinks.py`.

---

## Native Rust implementation under `rust/` shares on-disk and wire contracts

### Context

A Rust program — or a mixed Python and Rust job sharing one log directory — needs the same rank-aware sinks,
configuration hierarchy, rotation rules, JSON lines and call tracing without embedding a Python interpreter or
duplicating configuration files. Rust sources at the repository root would collide with Python's `tests/` and
`examples/` folders, which both `pytest` and `cargo` auto-discover.

### Decision

The Rust implementation lives in `rust/` (user ruling): `rust/Cargo.toml` joins `rust/loggair` and the proc-macro
crate `rust/loggair-macros`. The Python package layout is untouched, and both a standalone build
(`cd rust && cargo test --all-features`) and a multi-project Cargo workspace build work. Usage is
[`rust.md`](rust.md).

Three choices keep parity without coupling:

- **Shared on-disk and wire formats.** The crate compiles loguru's `<green>{time:...}</green>` format templates
  (failing fast on malformed colour tags). It reads `loggair.yaml`, `Cargo.toml` (`[package.metadata.loggair]`),
  `pyproject.toml` (`[tool.loggair]`), `~/.config/loggair/config.yaml` and the `LOGGAIR_*` variables. It writes the
  same startup (`YYYY-MM-DD_HH-MM-SS`) and runtime (`..._ffffff`) archive names, and emits the same
  `serialize: true` JSON lines and `loggair --json` diagnostic schema.
- **Lock-free hot path.** Engine state and experiment context sit in `ArcSwap` snapshots beside
  `MIN_SINK_FLOOR: AtomicU8` and `GENERATION: AtomicU64`, so a filtered-out call and a disabled `#[track]` /
  `#[spy]` wrapper cost only atomic loads (about 0.5 ns) and never lock per record.
- **Three-tier autoref specialization (`SpyRender`) for `#[spy]`.**
  `(&&SpyWrap(&arg)).__loggair_spy_render(multiline)` resolves `T: SpyRender` to its YAML configuration document,
  falls back to `T: Debug` (`{:?}`), then to `<TypeName>` for a type without `Debug`. So `#[spy]` puts no trait
  bound on user signatures, and the crate depends on no configuration framework.

### Consequences

- Python and Rust processes of one distributed job share `LOGGAIR_SCRIPT_NAME`, `RANK`, `NO_COLOR` and the
  `retention` purges safely.
- A new setting lands in both `loggair/settings.py` and `rust/loggair/src/settings.rs` (`DOCUMENTED_SETTINGS`), both
  pinned against `loggair.example.yaml` and `docs/configuration.md`.
- `#[track]` and `#[spy]` instrument an `async fn` across `.await` through a pinned `Future` wrapper
  (`TracedFuture`), measuring real completion latency, not future construction.

### Example

```rust
use loggair::{get_logger, info, spy, Logger, SpyRender};

static LOGGER: Logger = get_logger(module_path!());

struct ResNet { layers: usize }
impl SpyRender for ResNet {
    fn render_spy_yaml(&self) -> Option<String> {
        Some(format!("_target_: ResNet\nlayers: {}\n", self.layers))
    }
}

#[spy]
fn train(model: &ResNet, epochs: usize) {
    info!(LOGGER, "training {} epochs", epochs);
}
```

### What you may change

Internal channel or lock-free primitives, additional built-in webhook schemes under `--features alerts`, and extra
format specifiers. Never break compatibility with `loggair.yaml`, the archive filename patterns (`ARCHIVE_RE`), or
the `Settings` public key order (`rust/loggair/tests/test_settings_and_config.rs`).
