//! Bespoke configuration-file loader and shallow layer merger.
//!
//! Discovers and merges configuration files from lowest to highest priority:
//! 1. `$XDG_CONFIG_HOME/loggair/config.yaml` (or `~/.config/loggair/config.yaml`)
//! 2. `./pyproject.toml` (`[tool.loggair]`)
//! 3. `./Cargo.toml` (`[package.metadata.loggair]`, else `[workspace.metadata.loggair]`)
//! 4. `./loggair.yml`
//! 5. `./loggair.yaml`
//!
//! Merging is deliberately SHALLOW: a local `module_levels:` replaces a global one
//! wholesale, matching Python `loggair.config.load_config`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::Value;

/// Expand a leading `~` or `~/...` against `HOME` without touching other paths.
pub fn expand_tilde(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if raw == "~" {
        if let Ok(home) = env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home);
            }
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home).join(rest);
            }
        }
    }
    path.to_path_buf()
}

/// XDG configuration directory for Loggair (`$XDG_CONFIG_HOME/loggair` when
/// non-empty, else `~/.config/loggair`).
pub fn get_xdg_config_dir() -> PathBuf {
    let base = match env::var("XDG_CONFIG_HOME") {
        Ok(val) if !val.is_empty() => expand_tilde(Path::new(&val)),
        _ => expand_tilde(Path::new("~/.config")),
    };
    base.join("loggair")
}

/// Candidate configuration files in highest-to-lowest priority order.
pub fn config_file_candidates() -> Vec<PathBuf> {
    vec![
        PathBuf::from("loggair.yaml"),
        PathBuf::from("loggair.yml"),
        PathBuf::from("Cargo.toml"),
        PathBuf::from("pyproject.toml"),
        get_xdg_config_dir().join("config.yaml"),
    ]
}

fn load_yaml_file(path: &Path) -> Result<IndexMap<String, Value>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    if text.trim().is_empty() {
        return Ok(IndexMap::new());
    }
    let val: Value = serde_norway::from_str(&text).map_err(|e| e.to_string())?;
    match val {
        Value::Null => Ok(IndexMap::new()),
        Value::Object(map) => Ok(map.into_iter().collect()),
        other => Err(format!(
            "expected a YAML mapping at root, got {}",
            json_type_name(&other)
        )),
    }
}

fn toml_to_json_map(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<IndexMap<String, Value>, String> {
    let val = serde_json::to_value(table).map_err(|e| e.to_string())?;
    match val {
        Value::Object(map) => Ok(map.into_iter().collect()),
        _ => Ok(IndexMap::new()),
    }
}

fn load_pyproject_toml(path: &Path) -> Result<IndexMap<String, Value>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let root: toml::Table = toml::from_str(&text).map_err(|e| e.to_string())?;
    let Some(tool) = root.get("tool").and_then(|v| v.as_table()) else {
        return Ok(IndexMap::new());
    };
    let Some(section) = tool.get("loggair").and_then(|v| v.as_table()) else {
        return Ok(IndexMap::new());
    };
    toml_to_json_map(section)
}

fn load_cargo_toml(path: &Path) -> Result<IndexMap<String, Value>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let root: toml::Table = toml::from_str(&text).map_err(|e| e.to_string())?;
    if let Some(pkg_section) = root
        .get("package")
        .and_then(|v| v.as_table())
        .and_then(|p| p.get("metadata"))
        .and_then(|v| v.as_table())
        .and_then(|m| m.get("loggair"))
        .and_then(|v| v.as_table())
    {
        return toml_to_json_map(pkg_section);
    }
    if let Some(ws_section) = root
        .get("workspace")
        .and_then(|v| v.as_table())
        .and_then(|w| w.get("metadata"))
        .and_then(|v| v.as_table())
        .and_then(|m| m.get("loggair"))
        .and_then(|v| v.as_table())
    {
        return toml_to_json_map(ws_section);
    }
    Ok(IndexMap::new())
}

/// Load and shallowly merge all existing configuration files.
///
/// Corrupt files emit a warning to stderr and are skipped rather than aborting
/// startup, matching Python `loggair.config.load_config`.
pub fn load_config() -> IndexMap<String, Value> {
    let candidates = config_file_candidates();
    let mut final_cfg = IndexMap::new();

    for path in candidates.into_iter().rev() {
        if !path.is_file() {
            continue;
        }
        let loaded = match path.file_name().and_then(|n| n.to_str()) {
            Some("pyproject.toml") => load_pyproject_toml(&path),
            Some("Cargo.toml") => load_cargo_toml(&path),
            _ => load_yaml_file(&path),
        };
        match loaded {
            Ok(cfg) => {
                for (k, v) in cfg {
                    final_cfg.insert(k, v);
                }
            }
            Err(err) => {
                eprintln!(
                    "Loggair: Failed to load config from {}: {err}",
                    path.display()
                );
            }
        }
    }

    final_cfg
}

pub(crate) fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}
