//! Webhook / alerting sink: non-blocking queue on the log path, batched delivery in a worker.
//!
//! Mirrors Python `loggair.alerts`:
//! - `submit` only enqueues onto a `crossbeam_channel` — zero network I/O on the caller's thread.
//! - One background daemon thread (`loggair-alerts`) batches queued records and rate-limits
//!   deliveries by `alert_throttle` seconds (holding *before* delivering so alert storms collapse
//!   into one digest, and aborting the hold on `flush()` / `stop()`).
//! - Delivery failures are logged at `WARNING` with `loggair_alert_internal = true`, which the
//!   alert sink drops so a broken webhook never alerts about itself.
//! - Invalid URLs fail fast at `configure_logging()` time before spawning the worker thread.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, Sender};
#[cfg(feature = "alerts")]
use serde_json::json;

use crate::error::LoggairError;
use crate::level::Level;

/// Redact everything after `://` so diagnostics and `get_active_config()` never expose tokens.
pub fn redact_alert_urls(urls: &[String]) -> Vec<String> {
    urls.iter()
        .map(|u| match u.split_once("://") {
            Some((scheme, _)) if !scheme.is_empty() => format!("{scheme}://****"),
            _ => "****".to_string(),
        })
        .collect()
}

/// Pluggable transport trait for custom or test alert URL schemes.
pub trait AlertTransport: Send + Sync {
    fn deliver(&self, url: &str, title: &str, body: &str, top_level: Level) -> Result<(), String>;
}

static CUSTOM_SCHEMES: LazyLock<RwLock<HashMap<String, Arc<dyn AlertTransport>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Register a custom [`AlertTransport`] for `scheme` (case-insensitive, without `://`).
pub fn register_alert_scheme(scheme: &str, transport: Arc<dyn AlertTransport>) {
    let mut guard = CUSTOM_SCHEMES.write().unwrap_or_else(|e| e.into_inner());
    guard.insert(scheme.trim().to_ascii_lowercase(), transport);
}

#[derive(Clone)]
enum ResolvedEndpoint {
    Custom {
        url: String,
        transport: Arc<dyn AlertTransport>,
    },
    #[cfg(feature = "alerts")]
    Builtin { kind: BuiltinKind },
}

#[cfg(feature = "alerts")]
#[derive(Clone, Debug)]
enum BuiltinKind {
    JsonWebhook {
        endpoint: String,
    },
    Slack {
        endpoint: String,
        channel: Option<String>,
    },
    Discord {
        endpoint: String,
    },
    Teams {
        endpoint: String,
    },
    Telegram {
        endpoint: String,
        chat_id: String,
    },
}

fn resolve_endpoints(urls: &[String]) -> Result<Vec<ResolvedEndpoint>, LoggairError> {
    let custom_guard = CUSTOM_SCHEMES.read().unwrap_or_else(|e| e.into_inner());
    let mut endpoints = Vec::with_capacity(urls.len());

    for url in urls {
        let trimmed = url.trim();
        let Some((raw_scheme, rest)) = trimmed.split_once("://") else {
            return Err(LoggairError::AlertUrlInvalid { url: url.clone() });
        };
        let scheme = raw_scheme.to_ascii_lowercase();
        if scheme.is_empty() || rest.is_empty() {
            return Err(LoggairError::AlertUrlInvalid { url: url.clone() });
        }

        if let Some(transport) = custom_guard.get(&scheme) {
            endpoints.push(ResolvedEndpoint::Custom {
                url: trimmed.to_string(),
                transport: Arc::clone(transport),
            });
            continue;
        }

        #[cfg(feature = "alerts")]
        {
            let builtin = parse_builtin_url(&scheme, rest, url)?;
            endpoints.push(ResolvedEndpoint::Builtin { kind: builtin });
            continue;
        }

        #[cfg(not(feature = "alerts"))]
        {
            let known_builtin = matches!(
                scheme.as_str(),
                "json"
                    | "jsons"
                    | "http"
                    | "https"
                    | "slack"
                    | "discord"
                    | "teams"
                    | "msteams"
                    | "tgram"
            );
            if known_builtin {
                return Err(LoggairError::AlertsFeatureDisabled);
            }
            return Err(LoggairError::AlertUrlInvalid { url: url.clone() });
        }
    }

    Ok(endpoints)
}

#[cfg(feature = "alerts")]
fn parse_builtin_url(
    scheme: &str,
    rest: &str,
    full_url: &str,
) -> Result<BuiltinKind, LoggairError> {
    let invalid = || LoggairError::AlertUrlInvalid {
        url: full_url.to_string(),
    };
    match scheme {
        "http" | "https" => Ok(BuiltinKind::JsonWebhook {
            endpoint: full_url.trim().to_string(),
        }),
        "json" => Ok(BuiltinKind::JsonWebhook {
            endpoint: format!("http://{rest}"),
        }),
        "jsons" => Ok(BuiltinKind::JsonWebhook {
            endpoint: format!("https://{rest}"),
        }),
        "slack" => {
            let (tokens_part, channel) = match rest.split_once("/#") {
                Some((t, ch)) => (t, Some(format!("#{ch}"))),
                None => (rest.trim_end_matches('/'), None),
            };
            let parts: Vec<&str> = tokens_part.split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() < 3 {
                return Err(invalid());
            }
            Ok(BuiltinKind::Slack {
                endpoint: format!(
                    "https://hooks.slack.com/services/{}/{}/{}",
                    parts[0], parts[1], parts[2]
                ),
                channel,
            })
        }
        "discord" => {
            let parts: Vec<&str> = rest
                .trim_matches('/')
                .split('/')
                .filter(|s| !s.is_empty())
                .collect();
            if parts.len() < 2 {
                return Err(invalid());
            }
            Ok(BuiltinKind::Discord {
                endpoint: format!("https://discord.com/api/webhooks/{}/{}", parts[0], parts[1]),
            })
        }
        "teams" | "msteams" => {
            let endpoint = if rest.starts_with("http://") || rest.starts_with("https://") {
                rest.to_string()
            } else {
                format!("https://{rest}")
            };
            Ok(BuiltinKind::Teams { endpoint })
        }
        "tgram" => {
            let parts: Vec<&str> = rest
                .trim_matches('/')
                .split('/')
                .filter(|s| !s.is_empty())
                .collect();
            if parts.len() < 2 {
                return Err(invalid());
            }
            Ok(BuiltinKind::Telegram {
                endpoint: format!("https://api.telegram.org/bot{}/sendMessage", parts[0]),
                chat_id: parts[1].to_string(),
            })
        }
        _ => Err(invalid()),
    }
}

#[cfg(feature = "alerts")]
fn deliver_builtin(
    kind: &BuiltinKind,
    title: &str,
    body: &str,
    top_level: Level,
) -> Result<(), String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build();

    let (endpoint, payload) = match kind {
        BuiltinKind::JsonWebhook { endpoint } => (
            endpoint.as_str(),
            json!({
                "title": title,
                "message": body,
                "type": top_level.as_str().to_ascii_lowercase(),
            }),
        ),
        BuiltinKind::Slack { endpoint, channel } => {
            let mut obj = json!({
                "text": format!("*{title}*\n{body}"),
            });
            if let Some(ch) = channel {
                obj["channel"] = json!(ch);
            }
            (endpoint.as_str(), obj)
        }
        BuiltinKind::Discord { endpoint } => (
            endpoint.as_str(),
            json!({
                "content": format!("**{title}**\n{body}"),
            }),
        ),
        BuiltinKind::Teams { endpoint } => (
            endpoint.as_str(),
            json!({
                "title": title,
                "text": body,
            }),
        ),
        BuiltinKind::Telegram { endpoint, chat_id } => (
            endpoint.as_str(),
            json!({
                "chat_id": chat_id,
                "text": format!("{title}\n{body}"),
            }),
        ),
    };

    agent
        .post(endpoint)
        .send_json(payload)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[derive(Debug)]
struct QueuedAlert {
    text: String,
    level: Level,
}

#[derive(Default)]
struct SyncState {
    pending: usize,
    wake: bool,
    stopped: bool,
}

/// Non-blocking alert dispatcher owned by `EngineState`.
pub struct AlertDispatcher {
    redacted_urls: Vec<String>,
    tx: Sender<Option<QueuedAlert>>,
    sync: Arc<(Mutex<SyncState>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

fn current_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is a valid mutable stack buffer of 256 bytes; we ensure NUL termination.
        let rc =
            unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len() - 1) };
        if rc == 0 {
            let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..nul]) {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "localhost".to_string())
}

impl AlertDispatcher {
    /// Validate `urls` eagerly and start the background `loggair-alerts` delivery worker.
    pub fn new(
        urls: &[String],
        script_name: String,
        throttle_secs: f64,
    ) -> Result<Self, LoggairError> {
        let endpoints = resolve_endpoints(urls)?;
        let redacted_urls = redact_alert_urls(urls);
        let throttle = if throttle_secs > 0.0 {
            Duration::from_secs_f64(throttle_secs)
        } else {
            Duration::ZERO
        };

        let (tx, rx) = unbounded::<Option<QueuedAlert>>();
        let sync = Arc::new((Mutex::new(SyncState::default()), Condvar::new()));
        let sync_worker = Arc::clone(&sync);

        let handle = thread::Builder::new()
            .name("loggair-alerts".to_string())
            .spawn(move || run_worker(rx, endpoints, script_name, throttle, sync_worker))
            .map_err(|source| LoggairError::Io {
                path: "loggair-alerts".into(),
                source,
            })?;

        Ok(Self {
            redacted_urls,
            tx,
            sync,
            worker: Mutex::new(Some(handle)),
        })
    }

    pub fn redacted_urls(&self) -> &[String] {
        &self.redacted_urls
    }

    /// Enqueue a formatted record for background delivery (`O(channel.send)`, never blocks).
    pub fn submit(&self, text: String, level: Level) {
        {
            let (lock, _) = &*self.sync;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.stopped {
                return;
            }
            st.pending += 1;
        }
        if self.tx.send(Some(QueuedAlert { text, level })).is_err() {
            let (lock, cvar) = &*self.sync;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.pending = st.pending.saturating_sub(1);
            cvar.notify_all();
        }
    }

    /// Block until all submitted alerts have been delivered, or `timeout` elapses.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.sync;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.wake = true;
        cvar.notify_all();

        while st.pending > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_st, wait_res) = cvar
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
            if wait_res.timed_out() {
                break;
            }
        }
        let drained = st.pending == 0;
        // Clear lingering wake once drained so the next throttle window holds properly.
        st.wake = false;
        drained
    }

    /// Flush pending alerts and terminate the worker thread within `timeout`. Idempotent.
    pub fn stop(&self, timeout: Duration) {
        {
            let (lock, cvar) = &*self.sync;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.stopped {
                return;
            }
            st.stopped = true;
            st.wake = true;
            cvar.notify_all();
        }
        let _ = self.flush(timeout);
        let _ = self.tx.send(None);
        {
            let (lock, cvar) = &*self.sync;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.wake = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

fn run_worker(
    rx: Receiver<Option<QueuedAlert>>,
    endpoints: Vec<ResolvedEndpoint>,
    script_name: String,
    throttle: Duration,
    sync: Arc<(Mutex<SyncState>, Condvar)>,
) {
    let host = current_hostname();
    let mut last_delivery: Option<Instant> = None;

    while let Ok(Some(first)) = rx.recv() {
        let mut batch = vec![first];

        // Hold delivery until throttle window expires (abortable via `wake` on flush/stop).
        if !throttle.is_zero() {
            if let Some(prev) = last_delivery {
                let elapsed = prev.elapsed();
                if elapsed < throttle {
                    let remaining = throttle - elapsed;
                    let deadline = Instant::now() + remaining;
                    let (lock, cvar) = &*sync;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !st.wake && !st.stopped {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let (next_st, res) = cvar
                            .wait_timeout(st, deadline - now)
                            .unwrap_or_else(|e| e.into_inner());
                        st = next_st;
                        if res.timed_out() {
                            break;
                        }
                    }
                    st.wake = false;
                }
            }
        }

        let mut stop_after = false;
        while let Ok(next_opt) = rx.try_recv() {
            match next_opt {
                Some(item) => batch.push(item),
                None => {
                    stop_after = true;
                    break;
                }
            }
        }

        let top_level = batch.iter().map(|b| b.level).max().unwrap_or(Level::Error);
        let suffix = if batch.len() > 1 {
            format!(" (+{} more)", batch.len() - 1)
        } else {
            String::new()
        };
        let title = format!("[Loggair] {top_level} from {script_name} on {host}{suffix}");
        let body: String = batch.iter().map(|b| format!("{}\n", b.text)).collect();

        for ep in &endpoints {
            let res = match ep {
                ResolvedEndpoint::Custom { url, transport } => {
                    transport.deliver(url, &title, &body, top_level)
                }
                #[cfg(feature = "alerts")]
                ResolvedEndpoint::Builtin { kind } => {
                    deliver_builtin(kind, &title, &body, top_level)
                }
            };
            if let Err(err) = res {
                crate::core::emit_internal_alert_warning(&format!(
                    "Loggair: alert delivery failed: {err}"
                ));
            }
        }

        last_delivery = Some(Instant::now());
        {
            let (lock, cvar) = &*sync;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.pending = st.pending.saturating_sub(batch.len());
            if st.pending == 0 {
                cvar.notify_all();
            }
        }

        if stop_after {
            return;
        }
    }
}
