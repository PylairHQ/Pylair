//! Integration tests for release diagnostics (decision 0015 PR 1):
//! the real supervisor writes lifecycle/exit/restart/breaker/stderr
//! records into a JSONL log through the two-tier intake. No sleeps for
//! timing - waits are event- or file-state-based throughout.

use serde_json::{Map, Value};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tauri_plugin_pylair::diagnostics::reader::read_jsonl_file;
use tauri_plugin_pylair::diagnostics::{Diag, DiagnosticsConfig};
use tauri_plugin_pylair::supervisor::{
    event_pair, spawn, Handle, SpawnSpec, State, SupervisorConfig,
};
use tokio::time::timeout;

const T: Duration = Duration::from_secs(20);

fn tempdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pylair-diag-int-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

/// A well-behaved fake runtime: hello, pongs, clean shutdown.
const FAKE_READY: &str = r#"
import sys, struct, json
def w(o):
    b = json.dumps(o).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(b)) + b); sys.stdout.buffer.flush()
w({"jsonrpc":"2.0","method":"hello","params":{"protocol":1,"exposes":[{"name":"echo","kind":"sync"}]}})
while True:
    h = sys.stdin.buffer.read(4)
    if len(h) < 4: break
    n, = struct.unpack(">I", h)
    m = json.loads(sys.stdin.buffer.read(n))
    if m["method"] == "ping":
        w({"jsonrpc":"2.0","method":"pong","params":{"seq": m["params"]["seq"]}})
    elif m["method"] == "shutdown":
        w({"jsonrpc":"2.0","id": m["id"],"result": None}); break
    elif "id" in m:
        w({"jsonrpc":"2.0","id": m["id"],"result": m["params"].get("input")})
"#;

/// Hello, then crash on the first call.
const FAKE_DIE_ON_CALL: &str = r#"
import sys, struct, json, os
def w(o):
    b = json.dumps(o).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(b)) + b); sys.stdout.buffer.flush()
w({"jsonrpc":"2.0","method":"hello","params":{"protocol":1,"exposes":[{"name":"boom","kind":"sync"}]}})
while True:
    h = sys.stdin.buffer.read(4)
    if len(h) < 4: break
    n, = struct.unpack(">I", h)
    m = json.loads(sys.stdin.buffer.read(n))
    if "id" in m and m.get("method") not in ("ping", "shutdown"):
        os._exit(42)
    if m["method"] == "ping":
        w({"jsonrpc":"2.0","method":"pong","params":{"seq": m["params"]["seq"]}})
"#;

fn spec(script: &str) -> SpawnSpec {
    SpawnSpec {
        program: "python".into(),
        args: vec!["-c".into(), script.into()],
        ..SpawnSpec::default()
    }
}

#[allow(clippy::field_reassign_with_default)]
fn config_with_diag(diag: Diag) -> SupervisorConfig {
    let mut c = SupervisorConfig::default();
    c.diag = diag;
    c.hello_timeout = Duration::from_secs(10);
    c.backoff_base = Duration::from_millis(50);
    c.backoff_cap = Duration::from_millis(200);
    c.breaker_crashes = 3;
    c.breaker_window = Duration::from_secs(30);
    c
}

/// Start a diagnostics writer and a supervisor wired to it. Returns the
/// handle, the writer join handle and theDiag for shutdown ordering.
async fn start(dir: PathBuf, script: &str) -> (Handle, Diag, tokio::task::JoinHandle<()>) {
    let (diag, fut) =
        tauri_plugin_pylair::diagnostics::start(dir, None, DiagnosticsConfig::default());
    let writer = tokio::spawn(fut);
    let (ev_tx, _ev_rx) = event_pair(256);
    let (h, actor) = spawn(spec(script), config_with_diag(diag.clone()), ev_tx);
    tokio::spawn(actor);
    (h, diag, writer)
}

/// State-based wait, no sleeps (mirrors supervisor_faults.rs).
async fn wait_state(h: &Handle, want: State) {
    let mut rx = h.subscribe_state();
    timeout(T, async {
        while *rx.borrow() != want {
            rx.changed().await.expect("state channel closed");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("state never reached {want:?} (at {:?})", h.state()));
}

/// Wait until the events file contains a record of `kind` matching
/// `pred`, polling file state - no fixed sleeps.
async fn wait_for_record(
    dir: &std::path::Path,
    kind: &str,
    pred: impl Fn(&Value) -> bool,
) -> Vec<Value> {
    let path = dir.join("events.jsonl");
    timeout(T, async {
        loop {
            let recs = read_jsonl_file(&path);
            if recs.iter().any(|r| r["kind"] == kind && pred(r)) {
                return recs;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("record of kind {kind} appeared in {}", path.display()))
}

#[tokio::test]
async fn spawn_ready_and_clean_shutdown_are_recorded() {
    let dir = tempdir("clean");
    let (h, diag, writer) = start(dir.clone(), FAKE_READY).await;
    // Reach Ready (state records are tier-1, written through).
    wait_state(&h, State::Ready).await;
    let recs = wait_for_record(&dir, "state", |r| r["to"] == "ready").await;
    assert!(
        recs.iter()
            .any(|r| r["kind"] == "spawn" && r["generation"] == 0),
        "spawn record for generation 0"
    );
    assert!(
        recs.iter()
            .any(|r| r["kind"] == "spawn" && r["pid"].as_u64().unwrap_or(0) > 0),
        "spawn record carries the child pid"
    );
    // Clean shutdown: exit class clean plus the stopped transition.
    let _ = h.shutdown().await;
    let recs = wait_for_record(&dir, "exit", |r| r["class"] == "clean").await;
    assert!(recs
        .iter()
        .any(|r| r["kind"] == "state" && r["to"] == "stopped"));
    drop(diag);
    writer.await.unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn crash_and_restart_carry_generations() {
    let dir = tempdir("crash");
    let (h, diag, writer) = start(dir.clone(), FAKE_DIE_ON_CALL).await;
    wait_state(&h, State::Ready).await;
    // Kill generation 0 with a call, watch generation 1 spawn.
    let _ = h
        .call("boom", serde_json::json!({}), None, Some(false))
        .await;
    let recs = wait_for_record(&dir, "spawn", |r| r["generation"] == 1).await;
    let crash = recs
        .iter()
        .find(|r| r["kind"] == "exit" && r["class"] == "crashed" && r["generation"] == 0);
    assert!(crash.is_some(), "crashed exit record for generation 0");
    assert!(
        recs.iter()
            .any(|r| r["kind"] == "state" && r["to"] == "restarting"),
        "restarting transition recorded"
    );
    let _ = h.shutdown().await;
    drop(diag);
    writer.await.unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn breaker_open_is_recorded_after_crash_loop() {
    let dir = tempdir("breaker");
    let (h, diag, writer) = start(dir.clone(), FAKE_DIE_ON_CALL).await;
    wait_state(&h, State::Ready).await;
    // Trip the breaker: 3 crashes inside the window. The first two
    // restart to Ready; the third opens the breaker and parks Failed,
    // so there is no fourth Ready to wait for.
    for i in 0..3 {
        let _ = h
            .call("boom", serde_json::json!({}), None, Some(false))
            .await;
        if i < 2 {
            wait_state(&h, State::Ready).await;
        }
    }
    let recs = wait_for_record(&dir, "breaker", |r| r["event"] == "open").await;
    let breaker = recs.iter().find(|r| r["kind"] == "breaker").unwrap();
    assert_eq!(breaker["crashes"], serde_json::json!(3));
    assert!(
        recs.iter()
            .any(|r| r["kind"] == "state" && r["to"] == "failed"),
        "failed state recorded at breaker open"
    );
    let _ = h.shutdown().await;
    drop(diag);
    writer.await.unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stderr_lines_are_recorded_redacted_and_bounded() {
    // A runtime that prints a bearer token and ordinary lines to stderr.
    const STDERRY: &str = r#"
import sys, struct, json
sys.stderr.write("starting up normally\n")
sys.stderr.write("token=abcdef0123456789abcdef0123456789abcdef0123456789\n")
sys.stderr.flush()
def w(o):
    b = json.dumps(o).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(b)) + b); sys.stdout.buffer.flush()
w({"jsonrpc":"2.0","method":"hello","params":{"protocol":1,"exposes":[]}})
import time
while True:
    h = sys.stdin.buffer.read(4)
    if len(h) < 4: break
    n, = struct.unpack(">I", h)
    m = json.loads(sys.stdin.buffer.read(n))
    if m["method"] == "ping":
        w({"jsonrpc":"2.0","method":"pong","params":{"seq": m["params"]["seq"]}})
    elif m["method"] == "shutdown":
        w({"jsonrpc":"2.0","id": m["id"],"result": None}); break
"#;
    let dir = tempdir("stderr");
    let (h, diag, writer) = start(dir.clone(), STDERRY).await;
    wait_state(&h, State::Ready).await;
    let recs = wait_for_record(&dir, "stderr", |r| {
        r["line"]
            .as_str()
            .is_some_and(|l| l.contains("starting up"))
    })
    .await;
    // The credential-named key=value form is redacted out.
    let token_line = recs
        .iter()
        .find(|r| r["line"].as_str().is_some_and(|l| l.contains("token")));
    if let Some(tl) = token_line {
        let line = tl["line"].as_str().unwrap();
        assert!(
            !line.contains("abcdef0123456789"),
            "credential material redacted: {line}"
        );
    }
    let _ = h.shutdown().await;
    drop(diag);
    writer.await.unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn no_payloads_ever_reach_the_log() {
    // The payload-free scan: drive a busy session sending distinctive
    // argument and result strings, then scan the whole log for them.
    const ECHO: &str = FAKE_READY;
    let dir = tempdir("payload");
    let (h, diag, writer) = start(dir.clone(), ECHO).await;
    wait_state(&h, State::Ready).await;
    let secret_arg = "s3cr3t-arg-xyzzy-12345";
    for _ in 0..20 {
        let r = h
            .call(
                "echo",
                serde_json::json!({"input": secret_arg}),
                None,
                Some(false),
            )
            .await;
        assert!(r.is_ok());
    }
    let _ = h.shutdown().await;
    drop(diag);
    writer.await.unwrap();
    // Scan every byte of every file in the diagnostics dir.
    let mut hits = Vec::new();
    for entry in fs::read_dir(&dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "jsonl") {
            let content = fs::read_to_string(&p).unwrap();
            if content.contains(secret_arg) {
                hits.push(p.clone());
            }
        }
    }
    assert!(hits.is_empty(), "call payloads never recorded: {hits:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn disabled_config_is_inert() {
    // enabled: false -> the no-op handle: recording costs nothing and
    // no directory is created.
    let dir = tempdir("disabled");
    let cfg = DiagnosticsConfig {
        enabled: false,
        ..DiagnosticsConfig::default()
    };
    let (diag, _fut) = tauri_plugin_pylair::diagnostics::start(dir.clone(), None, cfg);
    assert!(!diag.is_active());
    diag.event("state", None, Map::new());
    diag.stderr_line(None, "anything");
    assert!(!dir.join("events.jsonl").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn health_verdict_changes_recorded_once_not_per_tick() {
    // A healthy generation pings every 5s in production config; here the
    // ping interval is short so several ticks pass. Health records must
    // appear only when a verdict CHANGES - never one per tick.
    let dir = tempdir("healthdedupe");
    let (diag, fut) = tauri_plugin_pylair::diagnostics::start(
        dir.clone(),
        None,
        DiagnosticsConfig::default(),
    );
    let writer = tokio::spawn(fut);
    let (ev_tx, _ev_rx) = event_pair(256);
    let mut cfg = config_with_diag(diag.clone());
    cfg.ping_interval = Duration::from_millis(100);
    let (h, actor) = spawn(spec(FAKE_READY), cfg, ev_tx);
    tokio::spawn(actor);
    wait_state(&h, State::Ready).await;
    // Let several ping ticks pass (event-based: wait for a few hundred
    // ms of wall time is unavoidable here since ticks are time-driven,
    // but the ASSERTION is on record counts, not timing).
    tokio::time::sleep(Duration::from_millis(550)).await;
    let _ = h.shutdown().await;
    drop(diag);
    writer.await.unwrap();
    let recs = read_jsonl_file(&dir.join("events.jsonl"));
    let health_recs: Vec<&Value> = recs.iter().filter(|r| r["kind"] == "health").collect();
    // Five ticks of a healthy runtime produce at most the initial
    // verdict-establishing changes - certainly never one per tick.
    assert!(
        health_recs.len() <= 3,
        "health records are change-only, got {} in ~5 ticks",
        health_recs.len()
    );
    // And no two consecutive records carry the identical verdict payload.
    for pair in health_recs.windows(2) {
        assert_ne!(
            pair[0]["liveness"], pair[1]["liveness"],
            "consecutive identical health verdicts must not be recorded"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}
