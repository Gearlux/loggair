//! Call tracing with `#[track]` and `#[spy]` (mirrors `examples/track_demo.py`).
//!
//! Runs standalone in a temporary directory and asserts every traced pattern.
//!
//! Run with:
//!     cargo run --example track_demo

use std::fs;

use loggair::{configure_logging, reconfigure, shutdown_logging, spy, track, Overrides, SpyRender};

#[track]
fn load(path: &str, n: usize) -> Vec<String> {
    vec![path.to_string(); n]
}

#[derive(Debug)]
struct PlainModel;

struct ConfigurableModel {
    layers: usize,
}

impl SpyRender for ConfigurableModel {
    fn render_spy_yaml(&self) -> Option<String> {
        Some(format!("_target_: ResNet\nlayers: {}\n", self.layers))
    }
}

#[spy]
fn train_plain(model: &PlainModel, epochs: usize, lr: f64) -> f64 {
    let _ = (model, epochs, lr);
    0.42
}

#[spy]
fn train_configurable(model: &ConfigurableModel, epochs: usize) -> f64 {
    let _ = (model, epochs);
    0.95
}

#[spy(cap = 32)]
fn summarize(values: Vec<i32>) -> usize {
    values.len()
}

#[track]
fn crash() {
    panic!("boom");
}

struct Pipeline {
    source: String,
    batch_size: usize,
}

#[spy]
impl Pipeline {
    fn new(source: &str, batch_size: usize) -> Self {
        Self {
            source: source.to_string(),
            batch_size,
        }
    }

    fn run(&self, limit: usize) -> usize {
        let _ = (&self.source, self.batch_size);
        self._prepare();
        limit
    }

    fn _prepare(&self) {}

    fn describe(kind: &str) -> &str {
        kind
    }
}

fn main() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let log_dir = tmp.path().to_path_buf();

    configure_logging(Overrides {
        log_dir: Some(log_dir.clone()),
        script_name: Some("track_demo".into()),
        console_level: Some("TRAIL".into()),
        file_level: Some("TRAIL".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .expect("configure");

    assert_eq!(load("/data/x.csv", 2).len(), 2);
    let _ = train_plain(&PlainModel, 7, 0.001);
    let _ = train_configurable(&ConfigurableModel { layers: 50 }, 7);
    let _ = summarize((0..40).collect());

    let _ = std::panic::catch_unwind(crash);

    let pipeline = Pipeline::new("/data/train", 64);
    assert_eq!(pipeline.run(100), 100);
    assert_eq!(Pipeline::describe("streaming"), "streaming");

    reconfigure(Overrides {
        console_level: Some("INFO".into()),
        file_level: Some("INFO".into()),
        colorize: Some(false),
        ..Default::default()
    })
    .expect("reconfigure");
    let _ = load("/data/never-logged.csv", 1);

    shutdown_logging();

    let text = fs::read_to_string(log_dir.join("track_demo.log")).expect("read log");
    assert!(text.contains("→ load()"));
    assert!(text.contains("→ train_plain(model=PlainModel, epochs=7, lr=0.001)"));
    assert!(text.contains("→ train_configurable(model={_target_: ResNet, layers: 50}, epochs=7)"));
    assert!(text.contains("← crash ✗ panic"));
    assert!(text.contains("→ Pipeline::new(source=\"/data/train\", batch_size=64)"));
    assert!(text.contains("→ Pipeline::run(limit=100)"));
    assert!(!text.contains("_prepare"));
    assert!(!text.contains("never-logged.csv"));
}
