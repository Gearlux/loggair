mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use loggair::{
    configure_logging, emit_warning, get_active_config, info, reconfigure, register_alert_scheme,
    shutdown_logging, spy, track, AlertTransport, Level, LoggairError, Overrides, SpyRender, TRAIL,
    TRAIL_NO,
};
use serde_json::Value;

#[test]
fn trail_level_is_severity_seven() {
    assert_eq!(TRAIL, "TRAIL");
    assert_eq!(TRAIL_NO, 7);
    assert_eq!(Level::Trail.no(), 7);
}

static EXPENSIVE_RENDER_CALLS: AtomicUsize = AtomicUsize::new(0);

struct CountingArg(i32);

impl std::fmt::Debug for CountingArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        EXPENSIVE_RENDER_CALLS.fetch_add(1, Ordering::Relaxed);
        write!(f, "CountingArg({})", self.0)
    }
}

struct NonDebugHandle;

struct MockConfigurable {
    layers: usize,
    name: &'static str,
}

impl SpyRender for MockConfigurable {
    fn render_spy_yaml(&self) -> Option<String> {
        Some(format!(
            "_target_: ResNet\nlayers: {}\nname: {}\n",
            self.layers, self.name
        ))
    }
}

#[spy]
fn spied_train(model: &MockConfigurable, count: CountingArg, opaque: &NonDebugHandle) -> usize {
    let _ = (count, opaque);
    model.layers
}

#[spy(cap = 18)]
fn spied_capped(values: Vec<i32>) -> usize {
    values.len()
}

#[spy(multiline = true)]
fn spied_multiline(models: Vec<MockConfigurable>) -> usize {
    models.len()
}

#[track]
fn tracked_panic() {
    panic!("deliberate boom");
}

#[spy]
async fn async_fetch(step: usize) -> usize {
    std::future::ready(step + 1).await
}

struct Pipeline {
    batch_size: usize,
}

#[spy]
impl Pipeline {
    fn new(batch_size: usize) -> Self {
        Self { batch_size }
    }

    fn run(&self, limit: usize) -> usize {
        self._prepare();
        self.untraced_metric() + limit + self.batch_size
    }

    fn _prepare(&self) {}

    #[spy(skip)]
    fn untraced_metric(&self) -> usize {
        1
    }
}

fn block_on_ready<F: std::future::Future>(fut: F) -> F::Output {
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    fn noop_clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(noop_clone, noop, noop, noop);

    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut pinned = Box::pin(fut);
    match pinned.as_mut().poll(&mut cx) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("expected ready future"),
    }
}

#[test]
fn track_and_spy_gate_on_generation_render_configurables_and_trace_impl_and_async() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("trace_logs");
    EXPENSIVE_RENDER_CALLS.store(0, Ordering::Relaxed);

    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("trace_suite".into()),
        file_level: Some("INFO".into()),
        console_level: Some("INFO".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    let model = MockConfigurable {
        layers: 50,
        name: "resnet50",
    };
    // TRAIL (7) < INFO (20): guard short-circuits BEFORE formatting any argument!
    assert_eq!(spied_train(&model, CountingArg(1), &NonDebugHandle), 50);
    assert_eq!(EXPENSIVE_RENDER_CALLS.load(Ordering::Relaxed), 0);

    // Enable TRAIL via reconfigure -> generation bumps and guard activates automatically.
    reconfigure(Overrides {
        file_level: Some("TRAIL".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    assert_eq!(spied_train(&model, CountingArg(7), &NonDebugHandle), 50);
    assert_eq!(EXPENSIVE_RENDER_CALLS.load(Ordering::Relaxed), 1);

    assert_eq!(spied_capped(vec![100, 200, 300, 400, 500, 600]), 6);
    assert_eq!(
        spied_multiline(vec![MockConfigurable {
            layers: 18,
            name: "small"
        }]),
        1
    );

    let p = Pipeline::new(32);
    assert_eq!(p.run(10), 43);

    let caught = std::panic::catch_unwind(tracked_panic);
    assert!(caught.is_err());

    assert_eq!(block_on_ready(async_fetch(41)), 42);
    shutdown_logging();

    let log_text = std::fs::read_to_string(log_dir.join("trace_suite.log")).unwrap();
    // Configurable rendered in flow YAML, Debug rendered normally, non-Debug rendered as `<Type>`.
    assert!(log_text.contains(
        "→ spied_train(model={_target_: ResNet, layers: 50, name: resnet50}, count=CountingArg(7), opaque=<test_tracing_interception_alerts_signals::NonDebugHandle>) [from "
    ));
    assert!(log_text.contains("← spied_train ("));
    // `cap = 18` truncated with ellipsis.
    assert!(log_text.contains("→ spied_capped(values=[100, 200, 300, 40…"));
    // `multiline = true` indented YAML block for container of configurables.
    assert!(log_text.contains("→ spied_multiline(models=\n    - _target_: ResNet"));
    // `impl Pipeline`: traced `new` and `run` (dropping `&self`), skipped `_prepare` and `untraced_metric`.
    assert!(log_text.contains("→ Pipeline::new(batch_size=32)"));
    assert!(log_text.contains("→ Pipeline::run(limit=10)"));
    assert!(!log_text.contains("_prepare"));
    assert!(!log_text.contains("untraced_metric"));
    // Panic logged `✗ panic` and re-raised.
    assert!(log_text.contains("← tracked_panic ✗ panic"));
    // Async function traced entry and exit across `.await`.
    assert!(log_text.contains("→ async_fetch(step=41)"));
    assert!(log_text.contains("← async_fetch ("));
}

#[test]
fn interception_bridges_log_and_tracing_with_excludes_and_third_party_defaults() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("intercept_logs");
    iso.write_file(
        "loggair.yaml",
        r#"
file_level: "DEBUG"
intercept_exclude:
  - "uvicorn"
module_levels:
  "httpx":
    file: "DEBUG"
"#,
    );

    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("intercept_test".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    // 1. Excluded logger (`uvicorn.access`) is ignored.
    log::info!(target: "uvicorn.access", "excluded access log");
    // 2. Chatty logger (`hyper`) defaults to WARNING -> INFO is dropped, WARN is kept.
    log::info!(target: "hyper::client", "chatty hyper info dropped");
    log::warn!(target: "hyper::client", "hyper warning kept");
    // 3. Chatty logger (`httpx`) explicitly tuned in `module_levels` -> DEBUG flows through!
    log::debug!(target: "httpx.pool", "tuned httpx debug kept");
    // 4. `tracing` crate events flow into the same log file.
    tracing::info!(target: "myapp::engine", step = 5, "tracing event routed");
    // 5. Captured warning helper.
    emit_warning("UserWarning", "deprecated parameter", "model.rs", 77);

    shutdown_logging();

    let text = std::fs::read_to_string(log_dir.join("intercept_test.log")).unwrap();
    assert!(!text.contains("excluded access log"));
    assert!(!text.contains("chatty hyper info dropped"));
    assert!(text.contains("hyper warning kept"));
    assert!(text.contains("tuned httpx debug kept"));
    assert!(text.contains("tracing event routed"));
    assert!(text.contains("UserWarning: deprecated parameter (model.rs:77)"));
}

struct MockWebhook {
    deliveries: std::sync::Mutex<Vec<(String, String)>>,
    should_fail: std::sync::atomic::AtomicBool,
}

impl AlertTransport for MockWebhook {
    fn deliver(
        &self,
        _url: &str,
        title: &str,
        body: &str,
        _top_level: Level,
    ) -> Result<(), String> {
        if self.should_fail.load(Ordering::Acquire) {
            return Err("simulated webhook 503".to_string());
        }
        self.deliveries
            .lock()
            .unwrap()
            .push((title.to_string(), body.to_string()));
        Ok(())
    }
}

#[test]
fn alert_dispatcher_validates_urls_batches_redacts_and_prevents_feedback_loops() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("alert_logs");

    // 1. Invalid URL fails fast before configuring.
    let bad = configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        alert_urls: Some(vec!["not-a-valid-url".to_string()]),
        ..Default::default()
    });
    assert!(matches!(bad, Err(LoggairError::AlertUrlInvalid { .. })));

    // 2. Register deterministic in-process mock scheme and verify batching + redaction + loop guard.
    let mock = Arc::new(MockWebhook {
        deliveries: std::sync::Mutex::new(Vec::new()),
        should_fail: std::sync::atomic::AtomicBool::new(false),
    });
    register_alert_scheme("mockhook", mock.clone());

    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("alert_job".into()),
        alert_urls: Some(vec!["mockhook://secret-token-123/channel".to_string()]),
        alert_level: Some("WARNING".into()),
        alert_throttle: Some(60.0),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    // `get_active_config()` redacts secret token.
    let active = get_active_config();
    assert_eq!(
        active.get("alert_urls"),
        Some(&serde_json::json!(["mockhook://****"]))
    );

    loggair::error!("disk quota near limit");
    shutdown_logging(); // aborts throttle wait deterministically

    assert_eq!(mock.deliveries.lock().unwrap().len(), 1);
    assert!(mock.deliveries.lock().unwrap()[0]
        .1
        .contains("disk quota near limit"));

    // 3. Failing delivery logs WARNING with `loggair_alert_internal` and NEVER re-alerts itself.
    mock.should_fail.store(true, Ordering::Release);
    loggair::error!("second failure event");
    shutdown_logging();

    let file_text = std::fs::read_to_string(log_dir.join("alert_job.log")).unwrap();
    assert!(file_text.contains("Loggair: alert delivery failed: simulated webhook 503"));
    assert_eq!(mock.deliveries.lock().unwrap().len(), 1);
}

#[cfg(feature = "alerts")]
#[test]
fn builtin_json_and_platform_webhooks_validate_urls_and_deliver_when_permitted() {
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::time::Instant;

    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("http_alert_logs");

    // Verify built-in URL parsers reject malformed platform URLs eagerly at configure time.
    for invalid in [
        "slack://only_one_token",
        "discord://only_id",
        "tgram://only_bot_token",
        "unknownscheme://host/path",
    ] {
        let res = configure_logging(Overrides {
            log_dir: Some(log_dir.clone()),
            alert_urls: Some(vec![invalid.to_string()]),
            ..Default::default()
        });
        assert!(
            matches!(res, Err(LoggairError::AlertUrlInvalid { .. })),
            "expected AlertUrlInvalid for {invalid}, got {res:?}"
        );
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // Probe whether this environment permits loopback `connect()` (sandboxed environments forbid it).
    match TcpStream::connect(addr) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            // Even when outbound sockets are blocked by an OS sandbox, verify the builtin
            // `json://` scheme configures, logs the failure internally once, and shuts down cleanly.
            configure_logging(Overrides {
                log_dir: Some(log_dir.clone()),
                script_name: Some("webhook_app".into()),
                alert_urls: Some(vec![format!("json://{addr}/notify")]),
                alert_throttle: Some(0.0),
                colorize: Some(false),
                ..Default::default()
            })
            .unwrap();
            loggair::error!("oom killer detected");
            shutdown_logging();
            let text = std::fs::read_to_string(log_dir.join("webhook_app.log")).unwrap();
            assert!(text.contains("Loggair: alert delivery failed:"));
            return;
        }
        Ok(probe_conn) => {
            drop(probe_conn);
            let _ = listener.accept(); // drain probe connection
        }
        Err(_) => {}
    }

    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                    return Some(req);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::yield_now();
                }
                Err(_) => return None,
            }
        }
        None
    });

    configure_logging(Overrides {
        log_dir: Some(log_dir),
        script_name: Some("webhook_app".into()),
        alert_urls: Some(vec![format!("json://{addr}/notify")]),
        alert_throttle: Some(0.0),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    loggair::error!("oom killer detected");
    shutdown_logging();

    let raw_http = server
        .join()
        .expect("server thread")
        .expect("received webhook request within deadline");
    assert!(raw_http.starts_with("POST /notify HTTP/1.1"));
    assert!(raw_http.contains("oom killer detected"));
}

#[cfg(unix)]
#[test]
fn runtime_signals_toggle_debug_mode_and_reload_edited_yaml() {
    let iso = common::IsolatedTest::new();
    let log_dir = iso.work_dir().join("sig_logs");
    iso.write_file("loggair.yaml", "retention: 5\n");

    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("sig_app".into()),
        file_level: Some("INFO".into()),
        console_level: Some("ERROR".into()),
        reload_signal: Some("SIGUSR1".into()),
        debug_signal: Some("SIGUSR2".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .unwrap();

    // 1. SIGUSR2 toggles debug mode ON
    let before = loggair::signals::signal_completed_count();
    unsafe {
        libc::raise(libc::SIGUSR2);
    }
    assert!(loggair::signals::wait_for_signal_count_past(
        before,
        Duration::from_secs(5)
    ));
    assert_eq!(
        get_active_config().get("debug_mode_active"),
        Some(&Value::Bool(true))
    );
    loggair::debug!("captured while debug mode is on");

    // 2. Second SIGUSR2 toggles debug mode OFF and restores INFO/ERROR
    let before2 = loggair::signals::signal_completed_count();
    unsafe {
        libc::raise(libc::SIGUSR2);
    }
    assert!(loggair::signals::wait_for_signal_count_past(
        before2,
        Duration::from_secs(5)
    ));
    assert_eq!(
        get_active_config().get("debug_mode_active"),
        Some(&Value::Bool(false))
    );
    loggair::debug!("dropped after debug mode off");

    // 3. Edit `loggair.yaml` and send SIGUSR1 -> reloads retention while preserving explicit `log_dir`!
    iso.write_file("loggair.yaml", "retention: 11\n");
    let before3 = loggair::signals::signal_completed_count();
    unsafe {
        libc::raise(libc::SIGUSR1);
    }
    assert!(loggair::signals::wait_for_signal_count_past(
        before3,
        Duration::from_secs(5)
    ));
    assert_eq!(get_active_config().get("retention"), Some(&Value::from(11)));

    info!("after reload");
    shutdown_logging();

    let text = std::fs::read_to_string(log_dir.join("sig_app.log")).unwrap();
    assert!(text.contains("Loggair debug mode ON (signal)"));
    assert!(text.contains("captured while debug mode is on"));
    assert!(text.contains("Loggair debug mode OFF (signal)"));
    assert!(!text.contains("dropped after debug mode off"));
    assert!(text.contains("after reload"));
}
