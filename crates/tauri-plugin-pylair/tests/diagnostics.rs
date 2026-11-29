//! Release diagnostics integration: real supervisor generations, stderr
//! intake, restart accounting and update markers feeding the JSONL writer.

use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri_plugin_pylair::diagnostics::{self, Diagnostics, DiagnosticsConfig};
use tauri_plugin_pylair::supervisor::{
    event_pair, spawn, AppPhase, Handle, RuntimeEvent, SpawnSpec, State, SupervisorConfig,
};
use tauri_plugin_pylair::update::{self, gate::GateOpts, Knobs, PendingFile, UpdateGate};
use tokio::time::timeout;

const T: Duration = Duration::from_secs(15);

fn tmp(name: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pylair-diag-it-{}-{}-{}",
        name,
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn start_diag(dir: PathBuf) -> (Diagnostics, tokio::task::JoinHandle<()>) {
    let (d, w) = diagnostics::start(dir, DiagnosticsConfig::default());
    (d, tokio::spawn(w.run()))
}

fn python() -> PathBuf {
    if let Ok(p) = std::env::var("PYLAIR_TEST_PYTHON") {
        return p.into();
    }
    for cand in ["python3", "python"] {
        let ok = std::process::Command::new(cand)
            .arg("-c")
            .arg("import sys;sys.exit(0 if sys.version_info>=(3,12) else 1)")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return cand.into();
        }
    }
    panic!("no python >=3.12 found for diagnostics tests");
}

fn spec(script: &str) -> SpawnSpec {
    SpawnSpec {
        program: python(),
        args: vec!["-c".into(), script.into()],
        ..Default::default()
    }
}

fn real_runtime_spec() -> SpawnSpec {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    SpawnSpec {
        program: python(),
        args: vec!["-m".into(), "pylair".into(), "testapp".into()],
        env: vec![(
            "PYTHONPATH".into(),
            root.join("python/pylair/src")
                .to_string_lossy()
                .into_owned(),
        )],
        cwd: Some(root.join("python/pylair/tests")),
        ..Default::default()
    }
}

fn fast_config(d: &Diagnostics) -> SupervisorConfig {
    let mut c = SupervisorConfig::default();
    c.hello_timeout = Duration::from_secs(3);
    c.ping_interval = Duration::from_millis(80);
    c.missed_pongs_to_kill = 3;
    c.backoff_base = Duration::from_millis(10);
    c.backoff_cap = Duration::from_millis(40);
    c.breaker_crashes = 2;
    c.breaker_window = Duration::from_secs(60);
    c.shutdown_grace = Duration::from_secs(2);
    c.loop_stall_kill = None;
    c.diagnostics = Some(d.clone());
    c
}

fn spawn_h(
    spec: SpawnSpec,
    config: SupervisorConfig,
    events: tauri_plugin_pylair::supervisor::EventBus,
) -> Handle {
    let (h, actor) = spawn(spec, config, events);
    tokio::spawn(actor);
    h
}

async fn wait_state(h: &Handle, want: State) {
    let mut rx = h.subscribe_state();
    timeout(T, async {
        while *rx.borrow_and_update() != want {
            rx.changed().await.expect("state channel closed");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("state never reached {want:?} (at {:?})", h.state()));
}

async fn eventually(cond: impl Fn() -> bool) -> bool {
    timeout(T, async {
        loop {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

/// The production builder records the same fan-out this pump mirrors. The
/// supervisor-owned spawn/exit/restart records are already inside the actor.
fn pump_events(
    mut rx: tauri_plugin_pylair::supervisor::EventDrain,
    d: Diagnostics,
    h: Handle,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let generation = h.health(None).generation;
            match &ev {
                RuntimeEvent::StateChanged { from, to, detail } => d.host(
                    "state",
                    Some(generation),
                    json!({
                        "from": format!("{from:?}").to_lowercase(),
                        "to": format!("{to:?}").to_lowercase(),
                        "detail": detail,
                    }),
                ),
                RuntimeEvent::Stderr(line) => d.stderr(Some(generation), line),
                RuntimeEvent::HealthChanged(x) => d.record(
                    "host",
                    "health",
                    x.get("generation").and_then(Value::as_u64),
                    x.clone(),
                ),
                RuntimeEvent::AppChanged(x) => d.record(
                    "host",
                    "app",
                    x.get("generation").and_then(Value::as_u64),
                    x.clone(),
                ),
                RuntimeEvent::Exposes(_) => {}
            }
        }
    })
}

fn rows(app_data: &std::path::Path) -> Vec<Value> {
    diagnostics::read_jsonl_lossy(&app_data.join("diagnostics").join("events.jsonl"))
}

const EXIT_NOW: &str = "import sys; sys.exit(1)";

#[tokio::test]
async fn crash_restart_and_breaker_records_carry_generation() {
    let dir = tmp("crash");
    let (d, writer) = start_diag(dir.clone());
    let mut c = fast_config(&d);
    c.breaker_crashes = 2;
    let (events, rx) = event_pair(64);
    let h = spawn_h(spec(EXIT_NOW), c, events);
    let pump = pump_events(rx, d.clone(), h.clone());
    wait_state(&h, State::Failed).await;
    d.flush().await;
    let rows = rows(&dir);
    let spawns: Vec<_> = rows
        .iter()
        .filter(|v| v["kind"] == "lifecycle" && v["event"] == "spawn")
        .collect();
    assert!(spawns.len() >= 2, "missing respawn records: {rows:?}");
    assert!(spawns.iter().all(|v| v["generation"].is_u64()));
    assert!(rows
        .iter()
        .any(|v| v["kind"] == "exit" && v["exit_kind"] == "crashed"));
    assert!(rows.iter().any(|v| {
        v["kind"] == "restart" && v["event"] == "crash_accounting" && v["crash_count"].is_u64()
    }));
    assert!(rows
        .iter()
        .any(|v| v["kind"] == "restart" && v["event"] == "breaker_open"));
    let _ = h.shutdown().await;
    drop(h);
    pump.abort();
    d.shutdown().await;
    writer.await.unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn real_runtime_records_ready_shutdown_stderr_health_once_and_no_payloads() {
    let dir = tmp("real");
    let (d, writer) = start_diag(dir.clone());
    let c = fast_config(&d);
    let (events, rx) = event_pair(128);
    let h = spawn_h(real_runtime_spec(), c, events);
    let pump = pump_events(rx, d.clone(), h.clone());
    wait_state(&h, State::Ready).await;

    let payload = "PAYLOAD_ARG_ZXQ9182";
    let echoed: Value = h
        .call(
            "echo_later",
            json!({"text": payload, "delay": 0.001}),
            None,
            Some(false),
        )
        .await
        .unwrap();
    assert_eq!(echoed, json!(payload));
    let answer: Value = h
        .call(
            "print_then_answer",
            json!({"text":"stderr-marker-zxq"}),
            None,
            Some(false),
        )
        .await
        .unwrap();
    assert_eq!(answer, json!("stderr-marker-zxq"));
    assert!(
        eventually(|| h.health(None).liveness.transport == "ok").await,
        "health verdict never became ok"
    );
    h.shutdown().await;
    wait_state(&h, State::Stopped).await;
    d.flush().await;

    let path = dir.join("diagnostics").join("events.jsonl");
    let raw = fs::read_to_string(&path).unwrap();
    let rows = rows(&dir);
    assert!(rows
        .iter()
        .any(|v| v["kind"] == "lifecycle" && v["event"] == "spawn"));
    assert!(rows
        .iter()
        .any(|v| v["kind"] == "state" && v["to"] == "ready"));
    assert!(rows
        .iter()
        .any(|v| v["kind"] == "lifecycle" && v["event"] == "shutdown_start"));
    assert!(rows
        .iter()
        .any(|v| v["kind"] == "lifecycle" && v["event"] == "shutdown_end"));
    assert!(rows.iter().any(|v| {
        v["kind"] == "stderr"
            && v["line"]
                .as_str()
                .is_some_and(|s| s.contains("stderr-marker-zxq"))
            && v["attribution"] == "certain"
            && v["call_id"].is_u64()
    }));
    assert!(
        !raw.contains(payload),
        "call argument/result leaked into diagnostics: {raw}"
    );
    drop(h);
    pump.abort();
    d.shutdown().await;
    writer.await.unwrap();
    let _ = fs::remove_dir_all(dir);
}

fn pending(from: &str, to: &str) -> PendingFile {
    PendingFile {
        from: from.into(),
        to: to.into(),
        to_sha256: Some("newsha".into()),
        artifact: "cache/artifact".into(),
        sha256: "cachedsha".into(),
        sig: "sigb64".into(),
        install_path: "install".into(),
        session_id: "sess-1".into(),
        install_mode: Some("current-user".into()),
        at_ms: Some(1),
        knobs: Knobs::default(),
    }
}

fn gate(dir: &std::path::Path, version: &str) -> std::sync::Arc<UpdateGate> {
    UpdateGate::with_dir(GateOpts {
        dir: dir.to_path_buf(),
        version: version.into(),
        knobs: Knobs::default(),
        install_mode: "current-user".into(),
        endpoints: vec![],
        rollback_url: None,
        session_id: Some("sess-1".into()),
        grace_ms: 20,
    })
}

#[tokio::test]
async fn update_ready_and_failed_markers_are_recorded_from_gate_harness() {
    let dir = tmp("update");
    let (d, writer) = start_diag(dir.clone());
    for (name, phase) in [("readycase", "ready"), ("failcase", "failed")] {
        let state = dir.join(name);
        fs::create_dir_all(&state).unwrap();
        let p = pending("1.0.0", "1.1.0");
        update::write_pending(&state, &p).unwrap();
        let g = gate(&state, "1.1.0");
        g.set_diagnostics(d.clone());
        g.note_component_pub("main", phase);
    }
    d.flush().await;
    let rows = rows(&dir);
    assert!(rows
        .iter()
        .any(|v| { v["kind"] == "update" && v["event"] == "ready_marker" && v["to"] == "1.1.0" }));
    assert!(rows.iter().any(|v| {
        v["kind"] == "update" && v["event"] == "failed_marker" && v["component"] == "main"
    }));
    d.shutdown().await;
    writer.await.unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn two_writers_racing_one_directory_leave_parseable_lines() {
    let dir = tmp("race");
    let (d1, w1) = start_diag(dir.clone());
    let (d2, w2) = start_diag(dir.clone());
    for i in 0..80 {
        d1.host("race", None, json!({"writer": 1, "i": i}));
        d2.host("race", None, json!({"writer": 2, "i": i}));
    }
    d1.flush().await;
    d2.flush().await;
    d1.shutdown().await;
    d2.shutdown().await;
    w1.await.unwrap();
    w2.await.unwrap();
    let rows = rows(&dir);
    assert!(rows.iter().any(|v| v["writer"] == 1));
    assert!(rows.iter().any(|v| v["writer"] == 2));
    assert!(
        rows.len() >= 100,
        "too much racing output was torn: {}",
        rows.len()
    );
    let _ = fs::remove_dir_all(dir);
}

/// Pongs once, then withholds them while still reading control: creates one
/// transport-missing verdict without letting the missed-pong kill fire.
const PONG_ONCE: &str = r#"
import sys, struct, json
def w(o):
    b = json.dumps(o).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(b)) + b); sys.stdout.buffer.flush()
w({"jsonrpc":"2.0","method":"hello","params":{"protocol":1,"exposes":[]}})
answered = False
while True:
    h = sys.stdin.buffer.read(4)
    if len(h) < 4: break
    n, = struct.unpack(">I", h)
    m = json.loads(sys.stdin.buffer.read(n))
    if m["method"] == "ping":
        if not answered:
            w({"jsonrpc":"2.0","method":"pong","params":{"seq": m["params"]["seq"]}})
            answered = True
    elif m["method"] == "shutdown":
        w({"jsonrpc":"2.0","id": m["id"],"result": None}); break
"#;

#[tokio::test]
async fn health_verdict_change_is_recorded_once_not_per_tick() {
    let dir = tmp("health");
    let (d, writer) = start_diag(dir.clone());
    let mut c = fast_config(&d);
    c.missed_pongs_to_kill = 1000;
    c.ping_interval = Duration::from_millis(40);
    let (events, rx) = event_pair(128);
    let h = spawn_h(spec(PONG_ONCE), c, events);
    let pump = pump_events(rx, d.clone(), h.clone());
    wait_state(&h, State::Ready).await;
    assert!(
        eventually(|| h.health(None).liveness.transport == "missing").await,
        "transport verdict never changed to missing"
    );
    // Let several ping ticks pass through the same verdict; polling health
    // is event/state based, while the writer flush below is the synchronization.
    for _ in 0..5 {
        assert!(eventually(|| h.health(None).liveness.missed_pongs >= 3).await);
    }
    h.shutdown().await;
    wait_state(&h, State::Stopped).await;
    d.flush().await;
    let rows = rows(&dir);
    let missing = rows
        .iter()
        .filter(|v| v["kind"] == "health" && v["liveness"]["transport"] == "missing")
        .count();
    assert_eq!(missing, 1, "missing verdict emitted per tick: {rows:?}");
    drop(h);
    pump.abort();
    d.shutdown().await;
    writer.await.unwrap();
    let _ = fs::remove_dir_all(dir);
}

const APP_PHASES: &str = r#"
import sys, struct, json
def w(o):
    b = json.dumps(o).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(b)) + b); sys.stdout.buffer.flush()
def comp(phase):
    w({"jsonrpc":"2.0","method":"app.component","params":{"name":"model","phase":phase}})
w({"jsonrpc":"2.0","method":"hello","params":{"protocol":1,"exposes":[]}})
comp("loading")
comp("ready")
while True:
    h = sys.stdin.buffer.read(4)
    if len(h) < 4: break
    n, = struct.unpack(">I", h)
    m = json.loads(sys.stdin.buffer.read(n))
    if m["method"] == "ping":
        w({"jsonrpc":"2.0","method":"pong","params":{"seq": m["params"]["seq"], "loop_stale_ms": 0}})
    elif m["method"] == "shutdown":
        w({"jsonrpc":"2.0","id": m["id"],"result": None}); break
"#;

#[tokio::test]
async fn app_component_phase_changes_are_recorded() {
    let dir = tmp("app");
    let (d, writer) = start_diag(dir.clone());
    let c = fast_config(&d);
    let (events, rx) = event_pair(64);
    let h = spawn_h(spec(APP_PHASES), c, events);
    let pump = pump_events(rx, d.clone(), h.clone());
    wait_state(&h, State::Ready).await;
    assert!(
        eventually(|| h.health(None).app.as_ref().is_some_and(|a| {
            a.components
                .get("model")
                .is_some_and(|c| c.phase == AppPhase::Ready)
        }))
        .await,
        "component never reached ready"
    );
    h.shutdown().await;
    wait_state(&h, State::Stopped).await;
    d.flush().await;
    let rows = rows(&dir);
    assert!(rows
        .iter()
        .any(|v| { v["kind"] == "app" && v["name"] == "model" && v["phase"] == "ready" }));
    drop(h);
    pump.abort();
    d.shutdown().await;
    writer.await.unwrap();
    let _ = fs::remove_dir_all(dir);
}

fn pump_events_record_stderr(
    mut rx: tauri_plugin_pylair::supervisor::EventDrain,
    d: Diagnostics,
    h: Handle,
    seen: Arc<Mutex<Vec<String>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let generation = h.health(None).generation;
            match &ev {
                RuntimeEvent::StateChanged { from, to, detail } => d.host(
                    "state",
                    Some(generation),
                    json!({
                        "from": format!("{from:?}").to_lowercase(),
                        "to": format!("{to:?}").to_lowercase(),
                        "detail": detail,
                    }),
                ),
                RuntimeEvent::Stderr(line) => {
                    seen.lock().unwrap().push(line.clone());
                    d.stderr(Some(generation), line);
                }
                RuntimeEvent::HealthChanged(x) => d.record(
                    "host",
                    "health",
                    x.get("generation").and_then(Value::as_u64),
                    x.clone(),
                ),
                RuntimeEvent::AppChanged(x) => d.record(
                    "host",
                    "app",
                    x.get("generation").and_then(Value::as_u64),
                    x.clone(),
                ),
                RuntimeEvent::Exposes(_) => {}
            }
        }
    })
}

#[tokio::test]
async fn runtime_stderr_is_certain_fanned_out_plain_and_app_events_recorded() {
    let dir = tmp("attribution");
    let (d, writer) = start_diag(dir.clone());
    let c = fast_config(&d);
    let (events, rx) = event_pair(256);
    let h = spawn_h(real_runtime_spec(), c, events);
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let pump = pump_events_record_stderr(rx, d.clone(), h.clone(), seen.clone());
    wait_state(&h, State::Ready).await;

    let marker = "fanout-marker-zxq";
    let answer: Value = h
        .call(
            "print_then_answer",
            json!({"text": marker}),
            None,
            Some(false),
        )
        .await
        .unwrap();
    assert_eq!(answer, json!(marker));
    let evented = eventually(|| {
        seen.lock()
            .unwrap()
            .iter()
            .any(|l| l == &format!("print: {marker}"))
    })
    .await;
    assert!(
        evented,
        "plain stderr fan-out did not carry the runtime line"
    );

    let emitted: Value = h
        .call("emit_app_event", json!({}), None, Some(false))
        .await
        .unwrap();
    assert_eq!(emitted, json!("emitted"));
    let boom = h
        .call("boom", json!(null), None, Some(false))
        .await
        .expect_err("boom is the traceback fixture");
    assert_eq!(boom.code, tauri_plugin_pylair::protocol::INTERNAL);
    h.call("thread_raises", json!(null), None, Some(false))
        .await
        .unwrap();
    h.call("call_excepthook", json!(null), None, Some(false))
        .await
        .unwrap();
    h.shutdown().await;
    wait_state(&h, State::Stopped).await;
    d.flush().await;

    let rows = rows(&dir);
    let py_line = rows.iter().find(|v| {
        v["kind"] == "stderr" && v["line"].as_str() == Some(format!("print: {marker}").as_str())
    });
    let py_line = py_line.unwrap_or_else(|| panic!("missing runtime stderr row: {rows:?}"));
    assert_eq!(py_line["source"], "runtime");
    assert_eq!(py_line["attribution"], "certain");
    assert!(py_line["call_id"].is_u64());
    assert!(rows.iter().any(|v| {
        v["kind"] == "stderr"
            && v["line"].as_str() == Some("raw fd-1 write")
            && v["source"] == "host"
            && v["attribution"] == "unattributed"
            && v.get("call_id").is_none()
    }));
    assert!(rows.iter().any(|v| {
        v["source"] == "app"
            && v["kind"] == "diagnostic"
            && v["name"] == "model.load_finished"
            && v["fields"]["model"] == "small"
            && v["fields"]["ms"] == 1234
            && v["fields"]["ok"] == true
    }));
    let traceback: Vec<&Value> = rows
        .iter()
        .filter(|v| {
            v["kind"] == "exception"
                && v["source"] == "runtime"
                && v["attribution"] == "certain"
                && v["line"].as_str().is_some_and(|l| {
                    l.contains("boom") || l == "Traceback (most recent call last):"
                })
        })
        .collect();
    assert!(
        traceback
            .iter()
            .any(|v| v["line"] == "Traceback (most recent call last):"),
        "missing traceback head in diagnostics: {rows:?}"
    );
    assert!(
        traceback.iter().any(|v| v["line"] == "ValueError: boom"),
        "missing traceback exception line in diagnostics: {rows:?}"
    );
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("ValueError: boom")),
        "call exception tracebacks must not join visible stderr"
    );
    for needle in [
        "RuntimeError: thread hook boom",
        "RuntimeError: sys hook boom",
    ] {
        assert!(
            rows.iter().any(|v| v["kind"] == "stderr"
                && v["source"] == "host"
                && v["line"].as_str().is_some_and(|l| l.contains(needle))),
            "missing fatal-hook fd line {needle}: {rows:?}"
        );
    }

    drop(h);
    pump.abort();
    d.shutdown().await;
    writer.await.unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn host_capabilities_is_the_first_frame_after_hello_acceptance() {
    let script = r#"
import sys, struct, json

def w(o):
    b = json.dumps(o).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(b)) + b)
    sys.stdout.buffer.flush()

w({"jsonrpc":"2.0","method":"hello","params":{"protocol":1,"exposes":[]}})
h = sys.stdin.buffer.read(4)
n, = struct.unpack(">I", h)
m = json.loads(sys.stdin.buffer.read(n))
print("first-frame:" + m.get("method", "missing"), file=sys.stderr, flush=True)
while True:
    h = sys.stdin.buffer.read(4)
    if len(h) < 4:
        break
    n, = struct.unpack(">I", h)
    m = json.loads(sys.stdin.buffer.read(n))
    if m.get("method") == "shutdown":
        w({"jsonrpc":"2.0","id":m["id"],"result":None})
        break
    if m.get("method") == "ping":
        w({"jsonrpc":"2.0","method":"pong","params":{"seq":m.get("params",{}).get("seq")}})
"#;
    let (events, mut rx) = event_pair(64);
    let h = spawn_h(spec(script), fast_config_no_diag(), events);
    let mut first = String::new();
    timeout(T, async {
        while let Some(ev) = rx.recv().await {
            if let RuntimeEvent::Stderr(line) = ev {
                if line.starts_with("first-frame:") {
                    first = line;
                    break;
                }
            }
        }
    })
    .await
    .expect("capability probe never reported its first inbound frame");
    assert_eq!(first.trim_end(), "first-frame:host.capabilities");
    h.shutdown().await;
    drop(h);
}

fn fast_config_no_diag() -> SupervisorConfig {
    let mut c = SupervisorConfig::default();
    c.hello_timeout = Duration::from_secs(3);
    c.ping_interval = Duration::from_millis(80);
    c.missed_pongs_to_kill = 3;
    c.backoff_base = Duration::from_millis(10);
    c.backoff_cap = Duration::from_millis(40);
    c.shutdown_grace = Duration::from_secs(2);
    c.loop_stall_kill = None;
    c
}
