# loggair — backlog

Open work for this project. Cross-project work lives in the workspace root `TASKS.md`. A finished entry is deleted;
git history is the record.

- [ ] **Add `tests/test_version.py`.** The workspace rule "Every Package Answers `<package>.__version__`" pins
  `__version__ == version("<distribution>")` in each project's `tests/test_version.py`; loggair has none
  (`loggair/__init__.py` reads `version("loggair")` with a `0.0.0.dev0` fallback). Done: the test exists and passes.
- [ ] **An empty `XDG_CONFIG_HOME` points the global config at `./loggair`.** `config.get_xdg_config_dir()` reads
  `os.getenv("XDG_CONFIG_HOME", "~/.config")`, so a variable that is set but empty gives the relative folder
  `loggair` and `~/.config/loggair/config.yaml` is not read, while the resolver treats every other empty variable
  as unset. Done: an empty value falls back to `~/.config` in `loggair/config.py`, as `rust/loggair/src/config.rs`
  already does, with a test.
- [ ] **`inherited=` on a plain function has no test.** `loggair/track.py` raises `TypeError` for it; nothing in
  `tests/test_track.py` asserts it. Done: a test asserts the error and its message.
- [ ] **`docs/tracing.md` and `docs/architecture.md` name Confluid,** a project that depends on Loggair ("Configured
  objects render as their configuration", "Older Confluid renders as a block…", the record "Rich parameter
  rendering…"). Decide with the user whether the optional integration may be named in a published base library's
  docs; if not, write "a configuration library".
