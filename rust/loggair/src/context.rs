//! Process-wide experiment context injected into every log record.
//!
//! Deliberately process-global rather than thread-local so background threads
//! (checkpoint savers, Rayon workers, data loaders) carry the `epoch` and `step`
//! set by the main training loop. Writers copy-on-write under a mutex and publish
//! an immutable `(fields, prebuilt_tag)` pair via [`ArcSwap`]; per-record readers
//! load the snapshot completely lock-free with zero string formatting per record.

use std::sync::{Arc, LazyLock, Mutex};

use arc_swap::ArcSwap;
use indexmap::IndexMap;
use serde_json::Value;

/// Immutable snapshot of the process-wide experiment context and its pre-rendered tag.
#[derive(Debug, Clone, Default)]
pub struct ContextSnapshot {
    pub fields: IndexMap<String, Value>,
    pub tag: String,
}

static WRITE_LOCK: Mutex<()> = Mutex::new(());
static CONTEXT: LazyLock<ArcSwap<ContextSnapshot>> =
    LazyLock::new(|| ArcSwap::from_pointee(ContextSnapshot::default()));

fn format_value_for_tag(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

fn build_snapshot(fields: IndexMap<String, Value>) -> Arc<ContextSnapshot> {
    let tag = if fields.is_empty() {
        String::new()
    } else {
        let joined = fields
            .iter()
            .map(|(k, v)| format!("{k}={}", format_value_for_tag(v)))
            .collect::<Vec<_>>()
            .join(" ");
        format!("{joined} | ")
    };
    Arc::new(ContextSnapshot { fields, tag })
}

/// Lock-free read of the current `(fields, prebuilt_tag)` snapshot for sink filters.
#[inline]
pub fn context_snapshot() -> Arc<ContextSnapshot> {
    CONTEXT.load_full()
}

/// Merge `fields` into the process-wide experiment context.
pub fn set_context<I, K, V>(fields: I)
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<Value>,
{
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut next = CONTEXT.load().fields.clone();
    for (k, v) in fields {
        next.insert(k.into(), v.into());
    }
    CONTEXT.store(build_snapshot(next));
}

/// Remove the named fields from the context, or clear ALL fields when `names` is empty.
pub fn clear_context(names: &[&str]) {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if names.is_empty() {
        CONTEXT.store(Arc::new(ContextSnapshot::default()));
        return;
    }
    let mut next = CONTEXT.load().fields.clone();
    next.retain(|k, _| !names.contains(&k.as_str()));
    CONTEXT.store(build_snapshot(next));
}

/// Return a cloned copy of the current experiment context mapping.
pub fn get_context() -> IndexMap<String, Value> {
    CONTEXT.load().fields.clone()
}

/// RAII guard returned by [`context`] that restores the exact entry snapshot on `Drop`.
pub struct ContextGuard {
    saved: Arc<ContextSnapshot>,
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        CONTEXT.store(Arc::clone(&self.saved));
    }
}

/// Scoped experiment context: merges `fields` on entry and restores the entry
/// snapshot wholesale when the returned [`ContextGuard`] is dropped.
pub fn context<I, K, V>(fields: I) -> ContextGuard
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<Value>,
{
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let saved = CONTEXT.load_full();
    let mut next = saved.fields.clone();
    for (k, v) in fields {
        next.insert(k.into(), v.into());
    }
    CONTEXT.store(build_snapshot(next));
    ContextGuard { saved }
}
