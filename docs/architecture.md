# Loggair — Architecture Decisions

Design rationale for mechanisms whose existence or shape is not obvious from the
user documentation: *why* something exists, what was deliberately rejected, and
what a change to it would ripple into.

The user-facing surface — how to configure a sink, how to use a decorator, how to
register your own extension — lives in the [README](../README.md) (the quickstart)
and the guides beside this file: [`configuration.md`](configuration.md),
[`operations.md`](operations.md) and [`tracing.md`](tracing.md). The
agent-facing rulebook lives in [`AGENTS.md`](../AGENTS.md). This file answers
"why is it built this way?"; those answer "how do I use it?" and "what must I not
break?".

---

## The `TRAIL` level is severity 7, and it is registered at package import

*2026-08-21, revised 2026-08-22*

### Context

Call tracing is the most voluminous output a logging system produces — two
records for every call of every decorated function. It needs a level of its own,
so it can be switched on without also switching on everything else at `DEBUG`.

The instinct is to put it *below* `TRACE` (severity 5), so that even a run at
`TRACE` stays free of it. At the time this was decided that was impossible: the
sinks carried a hardcoded `level="TRACE"` floor, which pinned loguru's
`core.min_level` to 5, and a level registered at 3 produced no output at all.

That constraint no longer exists — `_sink_floor` now computes each floor from the
configured levels (see the sink-floor record below), and a sub-`TRACE` level does
reach a sink. **The placement is therefore a choice, not a discovery**, and the
choice is unchanged: call tracing is noisier than tracing, so it sits under it.

A second constraint fixes *when* the level is registered, and that one still
holds. `resolve_settings()`
turns configured level names into numbers through `logger.level(name).no`, so a
config file carrying `file_level: TRAIL` fails at configure time if nothing has
registered the level yet:

```
ValueError: Level 'TRAIL' does not exist
```

Configuration must not depend on whether the user happened to import a particular
submodule first.

### Decision

`TRAIL` is registered at severity **7**, between `TRACE` (5) and `DEBUG` (10), by
`loggair/track.py` at module scope — and `loggair/__init__.py` imports that module
for the side effect as much as for the exports. Registration is
look-up-then-register, because re-registering an existing level raises.
`NullLogger._LEVELS` carries the same number so the kill-switch path answers
`level("TRAIL").no` consistently.

### Consequences

- A sink at `TRACE` shows call tracing too. Accepted deliberately: `TRACE` is the
  "everything" level, and call tracing belongs under it.
- No change to the configuration surface: `console_level`, `LOGGAIR_FILE_LEVEL`,
  `module_levels` and the diagnostic all resolve `TRAIL` through the same code
  path as every built-in level.
- Importing `loggair` now imports `loggair.track`, which imports `yaml` — already
  a hard dependency — and nothing else at module scope.
- Moving the level below `TRACE` requires first changing the sink floors (see the
  next record), and would silently emit nothing until that lands.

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

The severity number, including moving it below `TRACE` now that the floors are
computed — that is a product decision to take with the user, not a refactor. The
colour. Whether more levels are registered alongside it. What you may not change
is the registration happening at package import.

---

## The tracing decorators gate themselves instead of relying on `opt(lazy=True)`

*2026-08-21*

### Context

The standard loguru recipe for a tracing decorator wraps the call in
`logger.opt(lazy=True)` and passes callables for anything expensive to render, on
the understanding that loguru will not invoke them unless the level is enabled.
That understanding is wrong: loguru evaluates lazy arguments *after* the
`min_level` check the record has already passed, so they run for every record a
filter goes on to drop. Confirmed directly — a `lazy=` callable ran on 50 000 of
50 000 calls while both sinks discarded every record.

Fixing the sink floors (next record) restores loguru's early-out, but does not
finish the job, for a reason that matters: **the floor is per-sink, and a
decorator's question is per-logger**. A floor must accommodate the lowest
threshold any `module_levels` rule can impose on that sink, so one promoting rule
anywhere drops the floor for everything on it. With `file_level: INFO` and a rule
promoting `pkg.a` to `DEBUG`, the file floor is 10, and a `DEBUG` from `pkg.b`
clears it and is built in full before the filter discards it at that logger's real
threshold of 20 — 3.37 µs, the unfixed cost.

Measured on a decorated no-op function with `TRAIL` not enabled:

| | per call |
| --- | --- |
| undecorated call | 0.027 µs |
| decorated, entering loguru per call | 0.687 µs (two entries: enter and leave) |
| decorated, gating on `effective_level_no` | 0.085 µs |

The remaining 8× is the difference between "you may leave `@track` on your hot
path" and "you may not", which is what the decorator is for.

### Decision

`core.effective_level_no(name)` computes the lowest level number that can still
reach *any* sink for a given logger, applying the same `module_levels` rules the
sink filters apply — through `_matching_rule`, which both call, so the advertised
threshold cannot drift from the one records are gated on. Each wrapper caches
that number and compares against it before touching loguru:

```python
if generation != LoggingState.generation:
    log = get_logger(module)
    threshold = effective_level_no(module)
    generation = LoggingState.generation
if level_no < threshold:
    return func(*args, **kwargs)
```

The cache is invalidated by `LoggingState.generation`, an integer bumped by every
configure, reconfigure and reset — so a `reconfigure(console_level="TRAIL")`
switches live decorated functions on without any per-call resolution cost.

`effective_level_no` is public, because any caller with an expensive log payload
has the same problem.

### Consequences

- A switched-off decorator costs roughly one extra function call.
- The threshold is a *snapshot*. It is refreshed on generation change, not on
  every record, which is what makes it cheap; a mechanism that changed a
  threshold without touching the generation would go unnoticed by the guard.
- `effective_level_no` reads the live dispatcher to decide whether the alerting
  sink exists; the dispatcher is built exactly when `Settings.alert_urls` is
  non-empty, and that field is secret (never in `to_dict()`) because the URLs
  carry tokens.
- It is read-only and never triggers the lazy configuration; an unconfigured
  Loggair has no sinks, so nothing is reachable and the decorator stays inert
  until something configures.

### Example

```python
from loguru import logger
from loggair import effective_level_no

if logger.level("TRACE").no >= effective_level_no(__name__):
    logger.trace("tensor stats: {}", expensive_summary(batch))
```

### What you may change

The caching strategy, as long as a `reconfigure` still takes effect. The set of
sinks considered. What you may not remove is the guard itself: the sink floors
are already computed and it is still worth 8×, because per-sink and per-logger
are different questions.

---

## Sink level floors are computed, and every rule counts — including inert ones

*2026-08-22*

### Context

Loggair gates levels in `_make_sink_filter`, not at the loguru handler, because a
`module_levels` rule must be able to *lower* a threshold for one logger as well as
raise it — and a handler's own `level=` can only raise. So both sinks were added
with the floor pinned open:

```python
logger.add(sys.stderr, level="TRACE", filter=_make_sink_filter("console", c_no, module_rules), ...)
```

The filter got to make every decision, which was the point. The cost was that
loguru's one cheap early-out is keyed to that floor:

```python
if level_no < core.min_level:      # loguru/_logger.py, Logger._log
    return
```

`core.min_level` is the minimum across handlers. Pinned to 5, no record ever took
that branch: every `logger.debug()` in a process configured at `INFO` built its
full record — frame inspection, `aware_now()`, the record dict, argument
formatting — and was thrown away by the filter at the end. Measured: **3.4 µs**
per discarded call, in every consuming project, for logging nobody asked for.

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

By construction no record the filter would have accepted is dropped before
reaching it, so the filter remains the authority on every decision it used to
make. Measured after: **0.10 µs** for the same discarded call.

### Consequences

- Every disabled `trace()` / `debug()` call in every consumer gets ~32× cheaper.
- Sub-`TRACE` levels became reachable, which removes the constraint that
  originally forced `TRAIL` to sit above `TRACE` (first record).
- The floor lives inside `file_sink_params`, so the lazy-enqueue re-add in
  `_upgrade_to_enqueue` carries it unchanged; it is recomputed wherever sinks are
  rebuilt (`configure_logging`, `reconfigure`, and both runtime signals, which
  route through `configure_logging(force=True)`).
- It does **not** subsume `effective_level_no`: this floor is per-sink, that
  function is per-logger (second record).
- An externally added sink at a lower level still lowers `core.min_level`
  globally; Loggair's own sinks then reject at their own handler level, exactly
  as before.

Two narrowings look free and are not, which is the real content of this record:

- **Using the global level alone** kills every promoted record — a rule setting
  `file: DEBUG` under a global `ERROR` stops working entirely.
- **Skipping `workers_only` rules** because they cannot match in the configuring
  process kills promoted records in *forked* children, which inherit the parent's
  handler objects and therefore this floor. Verified: the child's records vanish,
  and that variant passed the entire test suite — 251 of 251 — before a test was
  written for it.

### Example

Config, and what each variant does with it:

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

The set of sinks the floor is computed for, if a sink is added. What you may not
do is narrow which rules contribute to it without first re-reading the table
above — and `test_sink_floor_admits_a_workers_only_promotion_in_a_forked_child`
exists to make that failure loud instead of silent.

---

## A trace line locates one place; the caller is named separately

*2026-08-22*

### Context

A tracing decorator has two locations to report — where the traced function is
defined, and who called it — and loguru's record has room for one. The first
implementation tried to carry both in the same three fields: `record["name"]` was
patched to the decorated function's module (so `module_levels` rules could select
it), while `opt(depth=1)` filled `function` and `line` from the caller's frame.

Run against a real trainer, that produced:

```
mypkg.trainer:_construct:1164 | → Trainer.__init__(...)
```

`mypkg/trainer.py` is 159 lines long, and `_construct` is in a configuration
framework's `engine.py`. The reference cannot be opened, and nothing in the line
says it is a composite of two files.

### Decision

All four location fields — `name`, `function`, `line`, `file` — are stamped from the
decorated function. The caller is appended to the **message** as
`[from module:function:line]`, where it is labelled and cannot be mistaken for the
record's own location. Only the entry line carries it; on exit it would be noise.

Two details are load-bearing:

- The caller's frame comes from `sys._getframe`, not `inspect.stack()`. Measured:
  0.097 µs against 128 µs, on a path that runs for every traced call.
- The location is read from `inspect.unwrap(func)`, not from `func`. Another
  decorator applied underneath supplies its own `__code__` while `functools.wraps`
  copies `__module__` across, which recreates exactly the same mismatch one layer
  down — observed with a validation wrapper beneath `@spy`, where the trace claimed
  line 454 of a 160-line file.

### Consequences

- `module_levels` targeting keeps working, because the name field is still the
  decorated function's module.
- Entry lines are ~25 characters longer.
- `record["file"]` is set to a small duck-typed object exposing `.name` and
  `.path`; loguru's `RecordFile` is private, and both `{file}` and `{file.path}`
  render from the stand-in correctly.

### Example

```
mypkg.trainer:build:2 | → build(model='resnet', epochs=3) [from engine:_construct:3]
mypkg.trainer:build:2 | ← build (1.4 ms)
```

Every location in a real 176-record trace was checked against its source file: all
13 distinct ones resolve to the exact `def` line of the function they name.

### What you may change

The suffix format, and whether the exit line repeats it. What you may not do is
merge the two locations back into one field triple, or read the code object from a
function without unwrapping it first.

---

## Rich parameter rendering is an optional, lazily-imported integration

*2026-08-21*

### Context

`@spy` logs what a function was called with. For a plain value, `repr` is the
right answer. For an object assembled by a configuration framework, `repr` gives
a memory address, while the interesting fact is how the object was *configured* —
which model, how many layers, which weights.

[Confluid](https://pypi.org/project/confluid/) can answer that: `dump(obj)`
returns the document an object reconstructs from. But it depends on Loggair, and
Loggair is published standalone — so a module-level import would be both an
import cycle and a hard dependency on a package Loggair's own CI does not install.

Handing it every value would also be wrong on two counts measured directly:
`dump` costs ~116 µs against 0.3 µs for `repr`, and its dumper emits a
`logger.warning` for any type it cannot spell back into a document — a true and
useful statement about configuration round-tripping, and a meaningless one in a
call trace.

### Decision

The import is local to the rendering function and its failure is a plain fallback
to `repr`, not an error. Only objects carrying the framework's own marker attribute
take that path; everything else is `repr`, complete by default, bounded by an
explicit `cap` argument. The one-line flow-style rendering is produced by
re-reading the emitted document and re-emitting it in flow style, which works
because the document is deliberately plain YAML.

Values render complete rather than abbreviated by default because a trace that
quietly elides the one argument you were chasing has failed at its only job.

### Consequences

- Loggair's dependencies are unchanged: loguru and PyYAML.
- Tests covering this path use `pytest.importorskip`, since the framework is
  absent from Loggair's own CI.
- A user who installs nothing extra still gets a complete, useful trace.
- Widening the integration to arbitrary values would reintroduce both the cost
  and the spurious warnings.

### Example

```
→ train(model={_target_: ResNet, layers: 50, pretrained: true}, epochs=7)   # framework installed
→ train(model=<myapp.ResNet object at 0x10883dd00>, epochs=7)               # without it
```

### The format is not stable, so the capability is probed rather than the version

*added 2026-08-22*

The single-line form re-reads the emitted document as YAML. That only works because
Confluid emits plain YAML — which it has not always done: `!class:X()` scalar tags
stood until 2026-08-11, and the plain `_target_:` mapping arrived in the unreleased
0.3.0 line. Every release through v0.2.0 therefore produces a document
`yaml.safe_load` refuses, and since Loggair declares no Confluid dependency, it has
no floor it could enforce and no say in which version a user has.

Two things follow. The fallback is the **block** document rather than `repr`: the
degradation costs the line, never the class name or the values, so the feature
still does its job on an old Confluid. And the decision is made by *attempting the
round trip once and remembering*, not by comparing version strings — a fork, a
backport or a git install can carry the fix while its metadata says otherwise, and
a check that contradicts `pip show` is worse than none. The version is reported in
the warning, which fires once per process and states what was observed rather than
ordering an upgrade that may not apply.

### What you may change

Which marker selects the rich path, and the flow/block rendering. What must not
change is the laziness of the import and the fallback: a hard dependency here is
a dependency cycle. Nor may the version become the decision — see above.

---

## Class decoration modifies the class in place, and inherited tracing is bounded

*2026-08-21, extended 2026-08-22*

### Context

`@track` and `@spy` accept a class, tracing the methods it defines. The obvious
implementations are a subclass with overridden methods, or a wrapper object.

Both break things that classes in this ecosystem routinely carry. A configuration
framework registers a class under its identity; pickling a spawn-started worker's
objects requires the class to be findable at its original dotted path;
`isinstance` checks against the original name must keep working.

### Decision

The decorator rebinds the traced methods as attributes of the same class object
and returns that object. Static- and classmethods are unwrapped, traced, and
re-wrapped in the same descriptor kind. Properties are skipped — reading one to
decide anything would fire its getter, and derived state behind a property is
precisely what a logging decision must not evaluate. Inherited methods are left
alone: they belong to the base class, and tracing them there is the honest place
to do it.

Async and generator methods are skipped with a single `DEBUG` line naming them.
Decorating such a function *directly* raises instead, because the user named that
one function explicitly: a synchronous wrapper would time only the call that
creates the coroutine or generator, and report a confident `0.0 ms` exit for work
that has not started. A plausible lie in a debugging tool is worse than a refusal.

Inherited methods were originally left alone entirely. Running this against a real
trainer showed why that is not enough, and why the answer still cannot be "trace
everything": a Lightning trainer class defines **one** traceable method and
inherits **167**, distributed like this:

| | traceable methods |
| --- | --- |
| the class itself | 1 |
| its own workspace's bases (three projects checked out beside it) | 31 |
| `pytorch_lightning` + mixins | 92 |
| `torch.nn.Module` | 44 |

Tracing the bottom two groups means a log line on `nn.Module.forward` for every
batch. The split that matters is therefore not *how far up the MRO* but *whose code
it is* — and the table shows those coincide: the useful bases are the ones checked
out beside the decorated class, the rest are installed packages.

So the bound is expressed as a scope over the whole MRO:

| `inherited=` | selects | on that trainer |
| --- | --- | --- |
| `False` / `"own"` | nothing inherited | 1 |
| `"package"` | bases sharing the decorated class's top-level package | 6 |
| `"source"` | bases whose module is not interpreter-owned | 32 |
| `True` / `"all"` | every base except `object` | 168 |

plus a base class as an **inclusive MRO boundary** and a callable as a predicate,
for cases the named scopes judge wrongly.

`"source"` asks the only question that survives a machine change: is there a file
to read? A module is interpreter-owned when its `__file__` sits under `sysconfig`'s
`purelib` / `platlib` / `stdlib` / `platstdlib`, `sys.prefix` or `sys.base_prefix`;
no `__file__` at all — builtins, C extensions — is never source. Those roots come
from `sysconfig` rather than from matching path shapes, because the common layout
puts the venv *inside* the source tree: `~/project/.venv/lib/python3.13/site-packages`
is nested under the very root it must be distinguished from, and only the
interpreter's own answer gets that right. Verified across editable checkouts,
site-packages installs, the stdlib and builtins.

**It filters the entire MRO rather than stopping at the first installed base**, and
that is the one subtle decision here. Linearization interleaves: this trainer's MRO
runs `ProgressReporting` (source), `ABC` (stdlib), `TorchRunner` (source),
`LightningModule` (installed). A walk that halts at the first installed class stops
at `ABC` and never reaches `TorchRunner`. Measured on four real trainers the two
readings give identical counts today, because the class after `ABC` happens to have
no traceable methods — so this is a structural guard, not a bug being fixed. It
costs nothing now and is invisible to catch later.

Wrappers are installed on the **decorated class**, shadowing the inherited name,
never on the base. Writing to the base would trace every subclass in the process;
for an `nn.Module` base that is every model. A name the class defines itself always
wins, because the override is what actually runs.

They are installed as a **descriptor**, not as a bare function, and that is not a
detail. Libraries decide "did the user implement this?" two ways. The `__code__`
style unwraps `functools.wraps` and was already satisfied. The raw-identity style is
not:

```python
# torch/nn/modules/module.py:2166 — and again at 2510 for set_extra_state
if getattr(self.__class__, "get_extra_state", Module.get_extra_state) is not Module.get_extra_state:
    destination[extra_state_key] = self.get_extra_state()
```

A wrapper installed under that name makes torch conclude the model implements
`get_extra_state`, call it, and hit the base's deliberate `RuntimeError` —
`state_dict()` dies at the first checkpoint save, caused by nothing but switching
tracing on. So `_TracedMethod.__get__` returns the original when accessed on the
class and the bound wrapper when accessed on an instance: the identity check sees
what it would have seen undecorated, instance calls are still traced, and a genuine
override still reads as one. The trade is that `Cls.method(obj)` runs untraced,
which is the direction to fail in — a missing trace line against a lost run.

### Consequences

- `SomeClass is decorated_SomeClass` — registration, pickling and `isinstance`
  are unaffected, because there is only ever one class object.
- Decoration is not reversible; the original functions are reachable only through
  each wrapper's `__wrapped__`.
- A class whose methods are added after decoration will not have them traced.
- `inherited=` on a plain function raises: a function has no bases, and silently
  accepting the argument would leave the author expecting traces that never come.
- Tracing depth follows your install layout: `pip install`ing a sibling project
  non-editably moves it into site-packages, and `"source"` stops reaching it.
  Defensible — you no longer have the source — but worth knowing.
- Decorating a class that is itself installed, with `"source"`, traces only its own
  methods. The alternative reading — "same root as the decorated class" — would
  trace all of `torch` from a `torch` subclass, which is worse.
- Measured on that trainer: `inherited=TrainerBase` (its own project's base class)
  took one run from 2 trace
  records to 176, covering `fit`, `training_step`, `validation_step`, the epoch
  hooks and `configure_optimizers`, with Lightning and torch untouched.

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

Which names are in scope (`__init__` and `__call__` are traced today; other
dunders and `_private` names are not). The spelling of the `inherited=` bound. What
you may not change is the in-place mutation without checking what depends on class
identity, or the rule that wrappers land on the decorated class rather than the
base.

---

## Rotation: Loggair renames at startup, loguru rotates at runtime, and a live log is never purged

*2026-07-05, extended 2026-08-24*

### Context

Three requirements pull on one log directory.

1. Every run gets a fresh file, so a log maps one-to-one onto an experiment. That is a
   *startup* event, once per run and not once per process.
2. A service that never restarts must still bound its file. That is a *runtime* event.
3. The directory is shared. A centralized `~/logs` holds the live `{name}.log` of every
   concurrently running script, and several processes of one run write the same file.

Loguru ships runtime rotation (`rotation=`, with `retention=` and `compression=` applied at
rotation time) but no startup rotation. A rename that races several writers splits their
streams, because each keeps writing to the inode it already holds.

### Decision

- **Startup rotation is Loggair's own.** `_rotate` renames `{name}.log` to
  `{name}.{timestamp}.log`, compresses it if asked, and prunes archives. For the shared file
  only the main process of rank 0 runs it. Loguru's sink-level `compression=` never fires on
  a rename Loggair made itself, so `_compress_file` does the compression, best-effort: on any
  failure it warns, removes a partial archive and keeps the original, so a rotated log is
  never lost.
- **Runtime rotation is loguru's.** The `rotation` value goes verbatim to `rotation=` on the
  file sink. Loguru validates it at `add()`, so a bad value fails at configure time and
  Loggair never parses sizes or times. `retention=` and `compression=` go in the same call,
  so a process that never restarts still prunes and compresses.
- **One rotator per file.** On the shared file, runtime rotation is applied only in the main
  process of rank 0. A spawn-started child that re-adds its own sink keeps its descriptor and
  keeps writing into the archive (a documented caveat); fork-inherited children write through
  the enqueue queue and are safe. With `worker_files=True` each process owns its file
  exclusively, so each rotates its own, at startup (`_rotate(..., force_owner=True)`) and at
  runtime.
- **Retention is per stem and counts archives only.** Both purges (`_rotate` and the startup
  sweep in `configure_logging`) match `_ARCHIVE_RE`: `{stem}.{timestamp}.log` with an optional
  `.gz`/`.zip`. `_TIMESTAMP_RE` accepts both naming schemes, the startup
  `YYYY-MM-DD_HH-MM-SS` and loguru's runtime form with a `_ffffff` microseconds suffix. The
  sweep also prunes stems left by earlier runs under other script names.
- **A bare `{name}.log` is never a purge candidate.** In a shared directory it may be the
  live sink of another running process; unlinking it discards that run's output while loguru
  keeps writing to the unlinked inode.
- **A purge tolerates candidates vanishing.** Another process may purge the same stem
  concurrently, so a candidate can disappear between the directory listing and the
  `stat()`/`unlink()`. No pre-check can close that race, which makes it the sanctioned
  try/except exception to checking first: skip the vanished file silently, never warn, still
  enforce `retention` on the survivors.

### Consequences

- A shared directory can hold any mix of startup and runtime archives of one stem, compressed
  or not, and one `retention` count governs them all.
- Another script's live log survives any number of this script's startups.
- Compression has one vocabulary, a closed `Literal["gz", "zip"]`. The validation set, the
  archive suffix and the purge regex all derive from it, so a new format is one edit.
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

The default `retention`, the set of compression formats (edit the `Literal`), and the archive
naming as long as `_ARCHIVE_RE` still recognises both schemes. Do not pass the sweep a bare
`{name}.log`, apply runtime rotation to a file several processes share, or reimplement
loguru's size and time parsing. Pins:
- `tests/test_forensics.py::test_sweep_never_deletes_other_scripts_live_logs`
- `tests/test_disable_and_compression.py::test_purge_tolerates_candidate_vanishing_before_stat`
- `tests/test_core.py::test_runtime_rotation_only_in_main_process`
- `tests/test_worker_files.py::test_worker_runtime_rotation_of_owned_file`

---

## Runtime control is by signal, never by polling

*2026-07-04*

### Context

A multi-week training job or a long-lived service needs its verbosity changed without a
restart: raise to `DEBUG` to diagnose an anomaly, or pick up an edited `loggair.yaml`. Three
mechanisms could do it: a thread that polls the config file, a POSIX signal, or a programmatic
`reconfigure()` call.

A signal handler is where this goes wrong. Python runs it on the main thread at an arbitrary
bytecode boundary. Loguru's handler and core locks are plain non-reentrant `threading.Lock`s,
so a `logger.remove()` or `logger.add()` from a handler that interrupted an in-flight `emit`
finds the lock held by its own thread and deadlocks.

### Decision

`reload_signal` and `debug_signal` are opt-in settings. Their handlers do one thing: start a
daemon thread (`_apply_signal_action`) and return, so the work waits for the lock like any
other thread. The thread is stored on `LoggingState.last_signal_thread`, which tests `join()`
instead of sleeping. Handlers are installed in the main process and main thread only.

Config-file polling was considered and rejected. A watcher thread in every process breaks the
zero-overhead principle for a feature most runs never use, and `reload_signal` already covers
the edit-then-apply workflow.

### Consequences

- A reload re-applies the arguments of the original `configure_logging` call
  (`LoggingState.last_kwargs`) under any overrides, so it only picks up changes for settings
  that came from env vars or config files. A setting pinned by an argument is not
  signal-reloadable.
- The debug toggle snapshots `last_kwargs` before raising both sinks to `DEBUG` and restores
  the snapshot when toggled off.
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

Which signals exist and their names. Do not call into loguru from a handler, and do not add a
polling watcher without first changing the zero-overhead requirement. Pins:
- `tests/test_core.py::test_debug_signal_toggles_debug_mode`
- `tests/test_core.py::test_reload_signal_applies_edited_config`
- `tests/test_core.py::test_reconfigure_preserves_explicit_args`

---

## The configuration loader is bespoke; a handler-spec loader was not adopted

*2026-07-04*

### Context

Loguru has a small third-party loader, `loguru-config`, that maps a config file directly onto
`logger.configure()`: the user declares raw sinks. It had a single release in 2023-07, about
545 lines, and no resolution hierarchy (one file, no env vars, no `pyproject.toml` table, no
XDG fallback) at the time it was evaluated.

Loggair's keys (`log_dir`, `script_name`, `rotation_on_startup`, `retention`, `compression`,
`module_levels`, `enqueue`, `serialize`) are not sinks. They are policies that Loggair
compiles into sinks, filters, rotation and pivot behavior and lazy enqueue.

### Decision

`loggair/config.py` stays: about 50 lines that find four locations (`loggair.yaml` or
`loggair.yml`, `pyproject.toml` under `[tool.loggair]`, the XDG `config.yaml`) and merge them
shallowly. `resolve_settings()` then layers function arguments and `LOGGAIR_*` env vars on
top.

### Consequences

- Raw handler specs would bypass rank-zero filtering, rank tags, `module_levels`, startup
  rotation and the colorize tri-state entirely.
- The shallow merge is documented behavior, not a bug: a local `module_levels:` replaces the
  global one wholesale.
- There is no second loader to keep in step with loguru's handler schema.

### Example

Measured with `~/.config/loggair/config.yaml` holding `retention: 3` and
`module_levels: {pkg.a: {file: DEBUG}}`, a local `loggair.yaml` holding
`module_levels: {pkg.b: {file: DEBUG}}`, and no env vars:

```
resolve_settings()["retention"]       -> 3                       # from the global file
resolve_settings()["module_levels"]   -> {'pkg.b': {'file': 'DEBUG'}}   # pkg.a replaced
```

With `LOGGAIR_RETENTION=7` in the environment, `retention` is `7` and `module_levels` is
unchanged.

### What you may change

The set of config locations, and the merge if the shallow rule is reconsidered with the user.
Do not hand sink definitions to a config file, and do not add a second precedence rule to the
hierarchy. Pins:
- `tests/test_config.py`
- `tests/test_core.py::test_configure_env_overrides_file`
- `tests/test_core.py::test_configure_args_overrides_env`

---

## `Settings` is the one declaration of the configuration; the docs are pinned to it

*2026-10-13*

### Context

Every setting used to be spelled in `core.py` nine times: the `resolve_settings`
signature, its per-key `resolve(...)` line, its return dict, the `configure_logging`
signature, the pass-through call, the local unpack, the `explicit` dict kept for
reloads, and the `get_active_config` docstring — plus the example YAML and the
reference table. Nothing failed when one was forgotten: a setting missing from the
return dict silently vanished from `get_active_config()` and the diagnostic, one
missing from the `explicit` dict silently stopped being reloadable by
`reconfigure()` and the signals. In two releases no setting was added, so the cost
had not been paid; the refactor was done because the shape invited the defect, not
because it had struck.

### Decision

`loggair/settings.py` holds a frozen, keyword-only dataclass `Settings` with one
field per public key of the resolved configuration, in the order the public mapping
always had. A settable field's metadata carries its `Spec`: the `LOGGAIR_*` variable,
whether config files may set it, the raw default, and the coercion applied to a value
from any source (`int`, the level validator, the comma-split for lists, ...).
`resolve()` walks the fields — presence-based, override then env then files then
default, exactly the old rule — then computes the derived fields (`script_name`,
`log_file`, `module_levels`, `is_main_process`, `rank`) and returns a `Compiled`
pair: the public `Settings` and the internals `configure_logging` needs (paths, parsed
rules, level numbers). `alert_urls` is a `secret` field: reachable in-process, dropped
by `Settings.to_dict()`, so no diagnostics payload can carry a token by accident.

`Overrides` is a `TypedDict(total=False)` naming what may be passed;
`configure_logging(*, force=False, **overrides: Unpack[Overrides])`,
`reconfigure(**overrides)` and `resolve_settings(**overrides)` take it. An unknown
key is refused by name before any side effect. The arguments are keyword-only — no
caller in the workspace passed them positionally.

Two pins hold the shape: `tests/test_settings.py` asserts that `Overrides` and the
settable `Settings` fields are the same set, and that every setting with a `Spec`
appears as a key and an `Env:` line in `loggair.example.yaml` and as a row in
`docs/configuration.md`. Adding a setting without its documentation fails there.

### Consequences

- A new setting is one `Settings` field plus one `Overrides` key, then the two
  documents the pin demands. `get_active_config()`, the diagnostic and the reload
  path pick it up without an edit.
- `resolve_settings()` returns a `Settings`, not a dict; `to_dict()` is the old
  mapping, key for key and in the same order, so `get_active_config()` and
  `python -m loggair --json` print exactly what they did.
- Validation runs in field order. With two invalid values in one configuration the
  first error reported may differ from before; with one it is the same message.
- `Settings` has no defaults: it is a resolved object, constructed only by
  `resolve()`. The raw defaults live in each field's `Spec` and are what the
  documentation pin checks.
- `signals.py` and `reconfigure()` forward a plain mapping to `core._configure`;
  only the public entry points carry the `Overrides` type.

### Example

```python
# loggair/settings.py
@dataclass(frozen=True, kw_only=True)
class Settings:
    retention: int = setting(5, env="LOGGAIR_RETENTION", coerce=as_int)
    ...

# a consumer
import loggair
s = loggair.resolve_settings(retention=0)       # presence wins: 0 stays 0
s.retention                                      # 0
s.to_dict()["retention"]                         # 0, in the mapping the diagnostic prints
loggair.configure_logging(retentoin=3)
# TypeError: loggair: unknown setting 'retentoin'; valid settings are alert_level, ...
```

### What you may change

The coercions, the field order (the public order follows it — change the golden
list in `tests/test_settings.py` deliberately), and which fields are derived. Do
not give `Settings` defaults, do not spell a setting outside the dataclass and
`Overrides`, and do not let `to_dict()` emit a `secret` field.

## Loggair starts on the first message, never on `get_logger()` alone (2026-10-26)

### Context

`get_logger()` configured Loggair. Libraries call it at module scope, so importing one started Loggair in any
program: a service manager listing the services its projects bring printed `Loggair initialized: <script>.log` on
every command, created that log file, installed signal handlers and took over the stdlib's logging — in a program
that never logged through Loggair. It also made a program's own `configure_logging(log_dir=...)` after its imports a
no-op.

### Decision

Before configuration `get_logger()` returns a stand-in, `core._DeferredLogger`, whose first attribute access (a
message, `bind`, `opt`, …) configures Loggair and which then passes every attribute to the logger it stands for. The
attribute is handed back to the caller, which calls it itself, so loguru's frame is the caller's. A dunder probe
starts nothing; the stand-in pickles as the `get_logger` call that made it. Once configured, `get_logger()` returns
the logger itself, as before.

### Consequences

- Importing a library prints and writes nothing until something logs.
- The stdlib's `logging` and `warnings` are intercepted from the first message, not from the first import.
- A `configure_logging(...)` between the imports and the first message is applied.

### Example

```python
from loggair import get_logger

logger = get_logger(__name__)   # nothing configured, nothing printed
logger.info("hello")            # "Loggair initialized: app.log", then "hello"
```

### What you may change

What counts as the first use (today: any non-dunder attribute). Never: configure on `get_logger()` again, or wrap the
logger's methods (the caller's frame would be lost).

## Loggair removes only the sinks it added (2026-11-26)

### Context

loguru's `logger` is one object shared by everything in the process. Configuring Loggair called `logger.remove()`
with no id, which deletes every sink, not only Loggair's: a test catching a warning with `logger.add(...)`, or a host
showing the log in a panel, stopped receiving records without a word. While `get_logger()` configured Loggair, that
happened at import, before most applications added a sink. Once Loggair started on the first message (the record
above), every sink added between the imports and the first message was deleted, and so was every sink in place at a
`reconfigure()`, a `force_no_color()`, the reload signal or a move to a new `log_dir`.

### Decision

Loggair keeps the id of every sink it adds (`LoggingState.console_sink_id`, `file_sink_id`, `alert_sink_id`), and a
configure or a pivot removes those ids and loguru's own stderr sink through `core._remove_own_sinks`, never anything
else. loguru's own sink is id 0, the first id loguru hands out, added when loguru is imported while `LOGURU_AUTOINIT`
is on (the default); with it off there is no such sink, id 0 is the application's first own sink, and Loggair leaves
it alone. `reset_logging()` keeps its bare `logger.remove()`: removing every sink is its documented job.

### Consequences

- A sink the application added receives every record from then on, through every configure.
- A message prints once: loguru's own stderr sink is still replaced by Loggair's console sink.
- An application that replaced loguru's stderr sink with its own before Loggair started now has both on the console;
  before, Loggair deleted its sink.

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
`logger.remove()` outside `reset_logging()`, and never remove id 0 while `LOGURU_AUTOINIT` is off.

---

## Native Rust implementation under `rust/` shares on-disk and wire contracts (2026-12-01)

### Context

A Rust consumer — or a mixed Python and Rust job sharing one log directory — needs the same rank-aware sinks, configuration hierarchy, rotation rules, JSON lines, and call tracing without embedding a Python interpreter or duplicating configuration files. At the same time, keeping Rust sources at the repository root would collide with Python's `<project>/tests/` and `<project>/examples/` folders, which both `pytest` and `cargo` auto-discover.

### Decision

The native Rust implementation lives in `rust/` (`rust/Cargo.toml` holding `rust/loggair` and the proc-macro crate `rust/loggair-macros`), leaving the Python package layout untouched while allowing both standalone Cargo builds (`cd rust && cargo test --all-features`) and multi-project Cargo workspace builds.

Three design choices preserve parity without coupling:

- **Shared on-disk and wire formats:** Rust `loggair` compiles Loguru's `<green>{time:...}</green>` format templates directly (failing fast on malformed color tags), reads `loggair.yaml` / `Cargo.toml` (`[package.metadata.loggair]`) / `pyproject.toml` (`[tool.loggair]`) / `~/.config/loggair/config.yaml` and `LOGGAIR_*` env vars, writes identical startup (`YYYY-MM-DD_HH-MM-SS`) and runtime (`..._ffffff`) archive names, and emits the same `serialize: true` JSON-lines and `loggair --json` diagnostic schemas.
- **Lock-free hot path:** engine state and experiment context sit in `ArcSwap` snapshots alongside `MIN_SINK_FLOOR: AtomicU8` and `GENERATION: AtomicU64`, so filtered-out calls and disabled `#[track]` / `#[spy]` wrappers cost only atomic loads (~0.5 ns) and never lock per record.
- **3-tier autoref specialization (`SpyRender`) for `#[spy]`:** `(&&SpyWrap(&arg)).__loggair_spy_render(multiline)` resolves `T: SpyRender` to its YAML configuration document, falls back to `T: Debug` (`{:?}`), and falls back to `<TypeName>` for non-`Debug` types — so `#[spy]` imposes no trait bounds on user signatures and `loggair` carries zero dependency on any configuration framework.

### Consequences

- Python and Rust processes in one distributed job share `LOGGAIR_SCRIPT_NAME`, `RANK`, `NO_COLOR`, and `retention` purges safely.
- Adding a setting requires updating both `loggair/settings.py` and `rust/loggair/src/settings.rs` (`DOCUMENTED_SETTINGS`), both pinned against `loggair.example.yaml` and `docs/configuration.md`.
- `#[track]` and `#[spy]` instrument `async fn` across `.await` via a pinned `Future` wrapper (`TracedFuture`), measuring real completion latency rather than future construction.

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

Internal channel or lock-free primitives, additional built-in webhook schemes under `--features alerts`, and extra format specifiers. Never break compatibility with `loggair.yaml`, archive filename patterns (`ARCHIVE_RE`), or the `Settings` public key order (`test_settings_and_config.rs`).
