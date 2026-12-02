//! Runtime support for `#[track]` and `#[spy]` call tracing, including zero-dependency
//! `Confluid` parameter rendering via 3-tier autoref specialization ([`SpyRender`]).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::{Context, Poll};
use std::time::Instant;

use indexmap::IndexMap;
use pin_project_lite::pin_project;
use serde_json::Value;

use crate::core::{emit_raw_record, refresh_trace_guard, GENERATION};
use crate::level::Level;

/// Trait implemented by configurable objects (such as `Confluid`'s `#[configurable]` types)
/// so `#[spy]` renders them as their configuration YAML document rather than a Debug struct
/// or memory address — without `loggair` ever depending on `confluid`.
pub trait SpyRender {
    /// Return a YAML configuration document representing `self`, or `None` to fall back.
    fn render_spy_yaml(&self) -> Option<String>;
}

impl<T: SpyRender + ?Sized> SpyRender for &T {
    fn render_spy_yaml(&self) -> Option<String> {
        (**self).render_spy_yaml()
    }
}

impl<T: SpyRender + ?Sized> SpyRender for &mut T {
    fn render_spy_yaml(&self) -> Option<String> {
        (**self).render_spy_yaml()
    }
}

impl<T: SpyRender + ?Sized> SpyRender for Box<T> {
    fn render_spy_yaml(&self) -> Option<String> {
        (**self).render_spy_yaml()
    }
}

impl<T: SpyRender + ?Sized> SpyRender for std::sync::Arc<T> {
    fn render_spy_yaml(&self) -> Option<String> {
        (**self).render_spy_yaml()
    }
}

impl<T: SpyRender> SpyRender for Option<T> {
    fn render_spy_yaml(&self) -> Option<String> {
        match self {
            Some(inner) => inner.render_spy_yaml(),
            None => Some("null".to_string()),
        }
    }
}

impl<T: SpyRender> SpyRender for [T] {
    fn render_spy_yaml(&self) -> Option<String> {
        let mut docs = Vec::with_capacity(self.len());
        for item in self {
            docs.push(item.render_spy_yaml()?);
        }
        let mut parsed = Vec::with_capacity(docs.len());
        for doc in &docs {
            parsed.push(serde_norway::from_str::<Value>(doc).ok()?);
        }
        serde_norway::to_string(&Value::Array(parsed)).ok()
    }
}

impl<T: SpyRender> SpyRender for Vec<T> {
    fn render_spy_yaml(&self) -> Option<String> {
        self.as_slice().render_spy_yaml()
    }
}

impl<K: AsRef<str>, V: SpyRender> SpyRender for BTreeMap<K, V> {
    fn render_spy_yaml(&self) -> Option<String> {
        let mut map = serde_json::Map::new();
        for (k, v) in self {
            let doc = v.render_spy_yaml()?;
            let val: Value = serde_norway::from_str(&doc).ok()?;
            map.insert(k.as_ref().to_string(), val);
        }
        serde_norway::to_string(&Value::Object(map)).ok()
    }
}

impl<K: AsRef<str>, V: SpyRender, S> SpyRender for HashMap<K, V, S> {
    fn render_spy_yaml(&self) -> Option<String> {
        let mut map = serde_json::Map::new();
        for (k, v) in self {
            let doc = v.render_spy_yaml()?;
            let val: Value = serde_norway::from_str(&doc).ok()?;
            map.insert(k.as_ref().to_string(), val);
        }
        serde_norway::to_string(&Value::Object(map)).ok()
    }
}

impl<K: AsRef<str>, V: SpyRender, S> SpyRender for IndexMap<K, V, S> {
    fn render_spy_yaml(&self) -> Option<String> {
        let mut map = serde_json::Map::new();
        for (k, v) in self {
            let doc = v.render_spy_yaml()?;
            let val: Value = serde_norway::from_str(&doc).ok()?;
            map.insert(k.as_ref().to_string(), val);
        }
        serde_norway::to_string(&Value::Object(map)).ok()
    }
}

// 0 = unprobed, 1 = supported, 2 = unsupported (warned once)
static FLOW_PROBE_STATE: AtomicU8 = AtomicU8::new(0);

fn format_yaml_flow(val: &Value) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            if !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
                && !matches!(s.as_str(), "true" | "false" | "null" | "yes" | "no")
            {
                s.clone()
            } else {
                format!("{s:?}")
            }
        }
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(format_yaml_flow).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{k}: {}", format_yaml_flow(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

fn indent_yaml_block(doc: &str) -> String {
    let trimmed = doc.trim_end_matches('\n');
    let mut out = String::from("\n");
    for (idx, line) in trimmed.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("    ");
        out.push_str(line);
    }
    out
}

/// Format a YAML document returned by [`SpyRender`] into single-line flow form or an
/// indented multiline block, probing flow capability once per process.
pub fn render_configurable_doc(doc: &str, multiline: bool) -> String {
    if multiline {
        return indent_yaml_block(doc);
    }
    if FLOW_PROBE_STATE.load(Ordering::Acquire) == 2 {
        return indent_yaml_block(doc);
    }
    match serde_norway::from_str::<Value>(doc) {
        Ok(val) => {
            FLOW_PROBE_STATE.store(1, Ordering::Release);
            format_yaml_flow(&val)
        }
        Err(_) => {
            if FLOW_PROBE_STATE.swap(2, Ordering::AcqRel) != 2 {
                emit_raw_record(
                    Level::Warning,
                    "loggair.track",
                    "loggair::track",
                    "render_configurable_doc",
                    file!(),
                    line!(),
                    "loggair: SpyRender emitted a document plain YAML parsing refused, so #[spy] is \
                     rendering configuration as an indented block instead of one line. \
                     Pass multiline = true to choose the block form explicitly.",
                    IndexMap::new(),
                    false,
                );
            }
            indent_yaml_block(doc)
        }
    }
}

/// Truncate `text` to `cap` characters with a trailing `…` if `cap` is `Some`.
pub fn apply_cap(mut text: String, cap: Option<usize>) -> String {
    if let Some(limit) = cap {
        if text.chars().count() > limit {
            text = text.chars().take(limit).collect::<String>();
            text.push('…');
        }
    }
    text
}

#[doc(hidden)]
pub fn reset_flow_probe_for_tests() {
    FLOW_PROBE_STATE.store(0, Ordering::Release);
}

// --- 3-Tier Autoref Specialization for `#[spy]` -------------------------------
// Tier 1 (`&&SpyWrap(&x)`): `T: SpyRender` -> YAML config document
// Tier 2 (`&SpyWrap(&x)`):  `T: Debug`     -> `format!("{:?}", x)`
// Tier 3 (`SpyWrap(&x)`):   any `T`        -> `<type_name>` (so non-Debug args still compile!)

#[doc(hidden)]
pub struct SpyWrap<'a, T: ?Sized>(pub &'a T);

#[doc(hidden)]
pub trait SpyTier1 {
    fn __loggair_spy_render(&self, multiline: bool) -> String;
}

#[doc(hidden)]
pub trait SpyTier2 {
    fn __loggair_spy_render(&self, multiline: bool) -> String;
}

#[doc(hidden)]
pub trait SpyTier3 {
    fn __loggair_spy_render(&self, multiline: bool) -> String;
}

impl<T: SpyRender + ?Sized> SpyTier1 for &&SpyWrap<'_, T> {
    fn __loggair_spy_render(&self, multiline: bool) -> String {
        match self.0.render_spy_yaml() {
            Some(doc) => render_configurable_doc(&doc, multiline),
            None => format!("<{}>", std::any::type_name::<T>()),
        }
    }
}

impl<T: fmt::Debug + ?Sized> SpyTier2 for &SpyWrap<'_, T> {
    fn __loggair_spy_render(&self, _multiline: bool) -> String {
        format!("{:?}", self.0)
    }
}

impl<T: ?Sized> SpyTier3 for SpyWrap<'_, T> {
    fn __loggair_spy_render(&self, _multiline: bool) -> String {
        let raw = std::any::type_name::<T>();
        let clean = raw
            .trim_start_matches('&')
            .trim_start_matches("mut ")
            .trim();
        format!("<{clean}>")
    }
}

/// Static definition site of a `#[track]` / `#[spy]` function.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct TraceSite {
    pub module: &'static str,
    pub function: &'static str,
    pub qualname: &'static str,
    pub file: &'static str,
    pub line: u32,
}

/// Check per-callsite cached threshold against `GENERATION`, refreshing only on configure/reconfigure.
#[doc(hidden)]
#[inline]
pub fn is_trace_enabled(
    level: Level,
    module: &'static str,
    cached_gen: &std::sync::atomic::AtomicU64,
    cached_thresh: &AtomicU8,
) -> bool {
    let cur_gen = GENERATION.load(Ordering::Acquire);
    let my_gen = cached_gen.load(Ordering::Acquire);
    let thresh = if my_gen != cur_gen || cur_gen == 0 {
        let (t, g) = refresh_trace_guard(module);
        cached_thresh.store(t, Ordering::Release);
        cached_gen.store(g, Ordering::Release);
        t
    } else {
        cached_thresh.load(Ordering::Acquire)
    };
    level.no() >= thresh
}

#[doc(hidden)]
pub fn emit_trace_entry(
    site: TraceSite,
    level: Level,
    params: &str,
    caller: &'static std::panic::Location<'static>,
) {
    let msg = format!(
        "→ {}({}) [from {}:{}]",
        site.qualname,
        params,
        caller.file(),
        caller.line()
    );
    emit_raw_record(
        level,
        site.module,
        site.module,
        site.function,
        site.file,
        site.line,
        &msg,
        IndexMap::new(),
        false,
    );
}

#[doc(hidden)]
pub fn emit_trace_exit(
    site: TraceSite,
    level: Level,
    timing: bool,
    started: Instant,
    failed: Option<&str>,
) {
    let elapsed_suffix = if timing {
        format!(" ({:.1} ms)", started.elapsed().as_secs_f64() * 1e3)
    } else {
        String::new()
    };
    let msg = match failed {
        Some(reason) => format!("← {} ✗ {}{}", site.qualname, reason, elapsed_suffix),
        None => format!("← {}{}", site.qualname, elapsed_suffix),
    };
    emit_raw_record(
        level,
        site.module,
        site.module,
        site.function,
        site.file,
        site.line,
        &msg,
        IndexMap::new(),
        false,
    );
}

/// RAII guard for synchronous `#[track]` / `#[spy]` calls: logs normal exit when
/// `finish_ok()` is called, or logs `✗ panic` if unwinding drops the guard early.
#[doc(hidden)]
pub struct SyncTraceGuard {
    site: TraceSite,
    level: Level,
    timing: bool,
    started: Instant,
    armed: bool,
}

impl SyncTraceGuard {
    #[inline]
    pub fn enter(
        site: TraceSite,
        level: Level,
        timing: bool,
        params: &str,
        caller: &'static std::panic::Location<'static>,
    ) -> Self {
        emit_trace_entry(site, level, params, caller);
        Self {
            site,
            level,
            timing,
            started: Instant::now(),
            armed: true,
        }
    }

    #[inline]
    pub fn finish_ok(mut self) {
        self.armed = false;
        emit_trace_exit(self.site, self.level, self.timing, self.started, None);
    }
}

impl Drop for SyncTraceGuard {
    fn drop(&mut self) {
        if self.armed {
            let reason = if std::thread::panicking() {
                "panic"
            } else {
                "aborted"
            };
            emit_trace_exit(
                self.site,
                self.level,
                self.timing,
                self.started,
                Some(reason),
            );
        }
    }
}

pin_project! {
    /// Instrumented `Future` wrapper for `async fn` decorated with `#[track]` / `#[spy]`.
    #[doc(hidden)]
    pub struct TracedFuture<F> {
        #[pin]
        inner: F,
        site: TraceSite,
        level: Level,
        timing: bool,
        entry_params: Option<String>,
        caller: &'static std::panic::Location<'static>,
        started: Option<Instant>,
        completed: bool,
    }

    impl<F> PinnedDrop for TracedFuture<F> {
        fn drop(this: Pin<&mut Self>) {
            let this = this.project();
            if let Some(started) = *this.started {
                if !*this.completed {
                    let reason = if std::thread::panicking() { "panic" } else { "cancelled" };
                    emit_trace_exit(*this.site, *this.level, *this.timing, started, Some(reason));
                }
            }
        }
    }
}

impl<F> TracedFuture<F> {
    pub fn new(
        inner: F,
        site: TraceSite,
        level: Level,
        timing: bool,
        entry_params: String,
        caller: &'static std::panic::Location<'static>,
    ) -> Self {
        Self {
            inner,
            site,
            level,
            timing,
            entry_params: Some(entry_params),
            caller,
            started: None,
            completed: false,
        }
    }
}

impl<F: Future> Future for TracedFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if this.started.is_none() {
            let params = this.entry_params.take().unwrap_or_default();
            emit_trace_entry(*this.site, *this.level, &params, this.caller);
            *this.started = Some(Instant::now());
        }
        match this.inner.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(out) => {
                *this.completed = true;
                if let Some(started) = *this.started {
                    emit_trace_exit(*this.site, *this.level, *this.timing, started, None);
                }
                Poll::Ready(out)
            }
        }
    }
}
