//! Live per-app update state (decision 0011 §2). One `UpdateGate`
//! exists per app that carries a `plugins.updater` config block; it is
//! the host-side writer/reader of the `updater-state/` file contract
//! ([`super`]) — everything the watchdog will act on passes through
//! it.

use super::{
    effective_install_mode, health_update, new_session_id, phase, read_pending, state_dir,
    write_boot_marker, write_failed_marker, write_progress, write_ready_marker, Knobs, UpdatePhase,
    NO_COMPONENTS_GRACE_MS,
};
use crate::supervisor::{RuntimeEvent, State};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager, Runtime};

pub struct UpdateGate {
    /// `<app_data_dir>/updater-state` — shared with the watchdog.
    pub dir: PathBuf,
    /// The running bundle version (`version` in tauri.conf.json).
    pub version: String,
    /// knobs resolved from `plugins.pylair.update` + §2 defaults.
    pub knobs: Knobs,
    /// Effective install scope: "current-user" | "per-machine" —
    /// `bundle.windows.nsis.installMode` when visible, otherwise
    /// inferred from the install location (see
    /// [`super::effective_install_mode`]). Windows-only concept; the
    /// install command consults it on Windows only.
    pub install_mode: String,
    /// `plugins.updater.endpoints` — where updates are checked.
    pub endpoints: Vec<String>,
    /// `plugins.updater.rollbackUrl` — the `{{version}}` template
    /// naming each release's own manifest as its rollback manifest
    /// (§6): every release's `latest.json` is the signed description
    /// of that exact build.
    pub rollback_url: Option<String>,
    installing: AtomicBool,
    /// The `Update` stashed by `python_update_check`, consumed by
    /// download/install — held as the live object since `Update` is
    /// not `Clone`.
    #[cfg(feature = "updater")]
    pub(crate) offer: Mutex<Option<tauri_plugin_updater::Update>>,
    /// Verified artifact bytes stashed by `python_update_download`.
    #[cfg(feature = "updater")]
    pub(crate) downloaded: Mutex<Option<Vec<u8>>>,
    /// This generation's `app.component` phases — rebuilt on each
    /// generation via `seen_component`/`ready_seq` bookkeeping.
    components: Mutex<BTreeMap<String, String>>,
    seen_component: AtomicBool,
    /// Bumped at every runtime-Ready — invalidates outstanding grace
    /// timers from older generations.
    ready_seq: AtomicU64,
    /// False while the generation is not in Ready (dead, starting,
    /// restarting) — a stale grace timer must not confirm it.
    runtime_ready: AtomicBool,
    /// Session nonce for this process's pending window — written into
    /// pending.json by install; the watchdog keys ready markers on it.
    pub session_id: String,
    /// Grace window for a first component report (tests shrink it).
    grace_ms: u64,
    /// The newest component report the heartbeat has already written —
    /// a `progress.json` write happens only on NEW evidence, so a
    /// silent app stops refreshing the file (which is itself the
    /// rollback trigger).
    last_report_seen: Mutex<Option<std::time::Instant>>,
    /// Diagnostics are attached after construction because boot-marker
    /// bookkeeping is part of construction and is not itself an event.
    diagnostics: Mutex<Option<crate::diagnostics::Diagnostics>>,
}

impl UpdateGate {
    /// Build the gate for an updater-configured app; `None` when the
    /// conf carries no `plugins.updater` block (a feature-off or
    /// never-opted-in app gets no update surface at all).
    ///
    /// Boot marker: a launch of the pending version writes one
    /// `boots/` file — the watchdog's crash-loop evidence (§2).
    pub fn new<R: Runtime>(app: &AppHandle<R>) -> Option<Arc<Self>> {
        let conf = serde_json::to_value(app.config()).ok()?;
        let updater = conf.pointer("/plugins/updater")?;
        let data = app.path().app_data_dir().ok()?;
        let dir = state_dir(&data);
        let declared = match conf
            .pointer("/bundle/windows/nsis/installMode")
            .and_then(Value::as_str)
        {
            Some("perMachine") => "per-machine",
            Some("both") => "both",
            _ => "current-user",
        };
        // `bundle.windows.nsis` never reaches `app.config()`: tauri
        // codegen's `ToTokens` for `WindowsConfig` emits only
        // `webview_install_mode` (`..Default::default()` for every
        // other field), so `declared` is "current-user" on every real
        // app. The authoritative signal is the install location —
        // a per-user install cannot write under %ProgramFiles%.
        let install_mode =
            effective_install_mode(declared, &std::env::current_exe().unwrap_or_default());
        let gate = Self {
            dir: dir.clone(),
            version: conf
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            knobs: Knobs::from_conf(conf.pointer("/plugins/pylair")),
            install_mode: install_mode.to_string(),
            endpoints: updater
                .get("endpoints")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|e| e.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            rollback_url: updater
                .get("rollbackUrl")
                .and_then(Value::as_str)
                .map(String::from),
            installing: AtomicBool::new(false),
            #[cfg(feature = "updater")]
            offer: Mutex::new(None),
            #[cfg(feature = "updater")]
            downloaded: Mutex::new(None),
            components: Mutex::new(BTreeMap::new()),
            seen_component: AtomicBool::new(false),
            ready_seq: AtomicU64::new(0),
            runtime_ready: AtomicBool::new(false),
            session_id: new_session_id(),
            grace_ms: NO_COMPONENTS_GRACE_MS,
            last_report_seen: Mutex::new(None),
            diagnostics: Mutex::new(None),
        };
        let gate = Arc::new(gate);
        // Watchdog heartbeat (§2): while a pending window is open the
        // gate mirrors the newest `app.component` report into
        // progress.json — on a timer reading health's per-component
        // `ms_ago`, NOT an event. The events channel is bounded and a
        // report burst must never crowd genuine events out of it.
        {
            let weak = Arc::downgrade(&gate);
            let app = app.clone();
            let period = Duration::from_millis((gate.knobs.heartbeat_ms / 4).max(50));
            std::thread::spawn(move || loop {
                std::thread::sleep(period);
                let Some(g) = weak.upgrade() else {
                    return;
                };
                let newest_ms_ago = app
                    .try_state::<crate::PyRuntime>()
                    .map(|rt| rt.0.health(None))
                    .and_then(|s| s.app)
                    .and_then(|a| a.components.values().map(|c| c.ms_ago).min());
                let _ = g.progress_tick(newest_ms_ago);
            });
        }
        gate.note_boot();
        Some(gate)
    }

    /// Constructor for tests and non-app contexts: same gate, explicit
    /// inputs, no conf/AppHandle needed.
    #[doc(hidden)]
    pub fn with_dir(opts: GateOpts) -> Arc<Self> {
        let gate = Self {
            dir: opts.dir,
            version: opts.version,
            knobs: opts.knobs,
            install_mode: opts.install_mode,
            endpoints: opts.endpoints,
            rollback_url: opts.rollback_url,
            installing: AtomicBool::new(false),
            #[cfg(feature = "updater")]
            offer: Mutex::new(None),
            #[cfg(feature = "updater")]
            downloaded: Mutex::new(None),
            components: Mutex::new(BTreeMap::new()),
            seen_component: AtomicBool::new(false),
            ready_seq: AtomicU64::new(0),
            runtime_ready: AtomicBool::new(false),
            session_id: opts.session_id.unwrap_or_else(new_session_id),
            grace_ms: opts.grace_ms,
            last_report_seen: Mutex::new(None),
            diagnostics: Mutex::new(None),
        };
        gate.note_boot();
        Arc::new(gate)
    }

    pub fn set_diagnostics(&self, diagnostics: crate::diagnostics::Diagnostics) {
        *self.diagnostics.lock().unwrap() = Some(diagnostics);
    }

    pub(crate) fn diag_update(&self, event: &str, fields: serde_json::Value) {
        if let Some(d) = self.diagnostics.lock().unwrap().as_ref() {
            let mut obj = serde_json::Map::new();
            obj.insert("event".into(), serde_json::json!(event));
            if let serde_json::Value::Object(extra) = fields {
                obj.extend(extra);
            }
            d.host("update", None, serde_json::Value::Object(obj));
        }
    }

    /// Record update state left by a previous watchdog-driven boot. Marker
    /// files are persistent state, so this is an observation of that state
    /// at startup; the detailed watchdog decision lines are imported into
    /// upwatch.jsonl separately.
    pub(crate) fn record_startup_update_state(&self) {
        let state = health_update(&self.dir, false);
        match state.get("state").and_then(Value::as_str) {
            Some("ready") => self.diag_update("update_confirmation", json!({})),
            Some("rolled-back") => self.diag_update(
                "rollback_completion",
                json!({"detail": state.get("lastRollback").cloned().unwrap_or(Value::Null)}),
            ),
            Some("rollback-pending-approval") => self.diag_update(
                "rollback_pending_approval",
                json!({"detail": state.get("lastRollback").cloned().unwrap_or(Value::Null)}),
            ),
            _ => {}
        }
    }

    /// A launch of the pending version writes one `boots/` file — the
    /// watchdog's crash-loop evidence (§2 `max_boots`).
    fn note_boot(&self) {
        if let Some(p) = read_pending(&self.dir) {
            if p.to == self.version {
                if let Err(e) = write_boot_marker(&self.dir, &p, std::process::id()) {
                    eprintln!("[pylair] update: boot marker write failed: {e}");
                }
            }
        }
    }

    /// Tap on the supervisor event stream — called from the builder's
    /// event fan-out before webview delivery.
    pub fn on_event(self: &Arc<Self>, ev: &RuntimeEvent) {
        match ev {
            RuntimeEvent::StateChanged { to, .. } => {
                if *to == State::Ready {
                    self.note_ready();
                } else {
                    self.runtime_ready.store(false, Ordering::SeqCst);
                }
            }
            RuntimeEvent::AppChanged(v) => {
                let name = v.get("name").and_then(Value::as_str);
                let phase = v.get("phase").and_then(Value::as_str);
                if let (Some(n), Some(p)) = (name, phase) {
                    self.note_component(n, p);
                }
            }
            _ => {}
        }
    }

    /// Inputs for [`UpdateGate::with_dir`] — the gate minus the
    /// tauri.conf.json plumbing.
    #[doc(hidden)]
    pub fn note_ready_pub(self: &Arc<Self>) {
        self.note_ready();
    }

    /// Test access to the component-transition arm of [`Self::on_event`].
    #[doc(hidden)]
    pub fn note_component_pub(&self, name: &str, phase: &str) {
        self.note_component(name, phase);
    }

    /// Runtime reached Ready. A component-reporting app confirms via
    /// its components; a non-instrumented app confirms after a grace
    /// window in which no component report arrived
    /// (`NO_COMPONENTS_GRACE_MS` — the only wall clock on the confirm
    /// path, so a slow first component report is never misread as
    /// "no instrumentation").
    fn note_ready(self: &Arc<Self>) {
        self.runtime_ready.store(true, Ordering::SeqCst);
        let seq = self.ready_seq.fetch_add(1, Ordering::SeqCst) + 1;
        if self.seen_component.load(Ordering::SeqCst) {
            self.try_ready_marker();
            return;
        }
        let gate = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(gate.grace_ms));
            if gate.ready_seq.load(Ordering::SeqCst) != seq
                || !gate.runtime_ready.load(Ordering::SeqCst)
                || gate.seen_component.load(Ordering::SeqCst)
            {
                return;
            }
            gate.try_ready_marker();
        });
    }

    /// An `app.component` transition landed (decision 0007). A `failed`
    /// phase during the pending window writes the failed marker the
    /// watchdog treats as evidence of death; all-ready writes the
    /// ready marker.
    fn note_component(&self, name: &str, phase: &str) {
        self.seen_component.store(true, Ordering::SeqCst);
        self.components
            .lock()
            .unwrap()
            .insert(name.to_string(), phase.to_string());
        if phase == "failed" {
            if let Some(p) = read_pending(&self.dir) {
                if p.to == self.version {
                    match write_failed_marker(&self.dir, &p, name) {
                        Ok(_) => self.diag_update(
                            "failed_marker",
                            serde_json::json!({
                                "from": p.from,
                                "to": p.to,
                                "component": name,
                            }),
                        ),
                        Err(e) => eprintln!("[pylair] update: failed marker write failed: {e}"),
                    }
                }
            }
            return;
        }
        if phase == "ready" {
            let all = self
                .components
                .lock()
                .unwrap()
                .values()
                .all(|p| p == "ready");
            if all {
                self.try_ready_marker();
            }
        }
    }

    /// One heartbeat tick — the `new()` timer fires every
    /// `heartbeat_ms/4`; tests drive it directly. While a pending
    /// window targets the running version, a component report NEWER
    /// than the last written one refreshes `progress.json` (its mtime
    /// is the watchdog's "still alive" evidence — §2: live component
    /// progress keeps the window open until hard_cap_ms). No pending
    /// window, no writes at all; a silent app writes nothing, which is
    /// itself the silence the watchdog rolls back on.
    ///
    /// `newest_ms_ago` is the smallest `ms_ago` across
    /// `health().app.components` — `None` when no component has ever
    /// reported.
    ///
    /// Returns whether the file was written — the testable fact of
    /// the matter (byte equality is not: two writes inside one
    /// millisecond produce identical `at_ms`).
    #[doc(hidden)]
    pub fn progress_tick(&self, newest_ms_ago: Option<u64>) -> bool {
        let Some(p) = read_pending(&self.dir) else {
            return false;
        };
        if p.to != self.version {
            return false;
        }
        let Some(ago) = newest_ms_ago else {
            return false;
        };
        let newest = std::time::Instant::now()
            .checked_sub(Duration::from_millis(ago))
            .unwrap_or_else(std::time::Instant::now);
        {
            let last = self.last_report_seen.lock().unwrap();
            if last.is_some_and(|t| newest <= t) {
                return false;
            }
        }
        if let Err(e) = write_progress(&self.dir, &p, ago) {
            eprintln!("[pylair] update: progress write failed: {e}");
            return false;
        }
        // Record only on success: a failed write never moved the
        // file's mtime, so the same evidence deserves a retry.
        *self.last_report_seen.lock().unwrap() = Some(newest);
        true
    }

    /// Write `ready-<version>` if a pending update targets the running
    /// version. Re-reads pending.json at write time — the marker
    /// carries the file's CURRENT session_id, so a pending written by
    /// a newer install supersedes instead of satisfying stale state.
    fn try_ready_marker(&self) {
        let Some(p) = read_pending(&self.dir) else {
            return;
        };
        if p.to != self.version {
            return;
        }
        match write_ready_marker(&self.dir, &p) {
            Ok(_) => self.diag_update(
                "ready_marker",
                serde_json::json!({"from": p.from, "to": p.to}),
            ),
            Err(e) => eprintln!("[pylair] update: ready marker write failed: {e}"),
        }
    }

    /// `health().update` for this app.
    pub fn health(&self) -> Value {
        health_update(&self.dir, self.installing.load(Ordering::SeqCst))
    }

    /// The `updating` readiness component's phase, or `None` when no
    /// update activity exists to report.
    pub fn component_state(&self) -> Option<&'static str> {
        match phase(&self.dir, self.installing.load(Ordering::SeqCst)) {
            UpdatePhase::None => None,
            p => Some(p.as_str()),
        }
    }

    /// `installing` is process-local — the post-install process either
    /// exits (Windows) or continues until relaunch, so a flag
    /// suffices.
    pub fn set_installing(&self, v: bool) {
        self.installing.store(v, Ordering::SeqCst);
    }
}

/// Inputs for [`UpdateGate::with_dir`] — the gate minus the
/// tauri.conf.json plumbing.
pub struct GateOpts {
    pub dir: PathBuf,
    pub version: String,
    pub knobs: Knobs,
    pub install_mode: String,
    pub endpoints: Vec<String>,
    pub rollback_url: Option<String>,
    pub session_id: Option<String>,
    pub grace_ms: u64,
}
