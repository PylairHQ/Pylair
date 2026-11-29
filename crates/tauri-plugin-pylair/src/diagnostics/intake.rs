//! The producer-side handle. Two-tier by design (decision 0015 PR 1
//! requirement): lifecycle, generation, restart/breaker, health-verdict
//! and update records travel an unbounded low-volume channel that
//! stderr volume can never evict; stderr lines travel a bounded
//! drop-oldest queue whose evictions surface as `[dropped N stderr
//! lines]` marker records. Neither tier ever blocks its producer:
//! recording is a queue push, never file I/O.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Value};
use tokio::sync::mpsc;

use super::redact::redact_line;
use super::StderrMode;

/// Bounded stderr handoff capacity, matching the doc's 512-record
/// handoff queue.
pub const STDERR_QUEUE_CAP: usize = 512;

/// One record before the writer stamps `v`/`at`/`seq`/`source`.
pub struct Rec {
    pub kind: &'static str,
    pub generation: Option<u64>,
    pub source: &'static str,
    pub fields: Map<String, Value>,
}

impl Rec {
    pub fn new(kind: &'static str, generation: Option<u64>) -> Self {
        Self {
            kind,
            generation,
            source: "host",
            fields: Map::new(),
        }
    }

    pub fn field(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.fields.insert(key.to_string(), value.into());
        self
    }
}

/// The bounded stderr queue. Shape follows the supervisor's StderrSink:
/// evict-oldest with a cumulative drop counter the writer turns into
/// marker records, so the count can never be lost or double-counted.
pub struct StderrQueue {
    state: Mutex<StderrState>,
    pub notify: tokio::sync::Notify,
}

#[derive(Default)]
struct StderrState {
    q: VecDeque<Rec>,
    dropped: u64,
}

impl StderrQueue {
    pub(crate) fn new_pub() -> Self {
        Self {
            state: Mutex::new(StderrState::default()),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn push(&self, rec: Rec) {
        {
            let mut st = self.state.lock().unwrap();
            while st.q.len() >= STDERR_QUEUE_CAP {
                if st.q.pop_front().is_some() {
                    st.dropped += 1;
                } else {
                    break;
                }
            }
            st.q.push_back(rec);
        }
        self.notify.notify_one();
    }

    /// Drain everything queued; returns the records and the cumulative
    /// evicted count since the last drain.
    pub fn drain(&self) -> (Vec<Rec>, u64) {
        let mut st = self.state.lock().unwrap();
        let recs: Vec<Rec> = st.q.drain(..).collect();
        (recs, std::mem::take(&mut st.dropped))
    }
}

struct Inner {
    tier1: mpsc::UnboundedSender<Rec>,
    stderr: Arc<StderrQueue>,
    stderr_mode: StderrMode,
}

/// The cloneable producer handle. A `None` inner is the no-op form:
/// diagnostics disabled, misconfigured, or unwritable at startup, in
/// which case recording must cost nothing.
#[derive(Clone, Default)]
pub struct Diag {
    inner: Option<Arc<Inner>>,
}

impl std::fmt::Debug for Diag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Diag")
            .field("active", &self.inner.is_some())
            .finish()
    }
}

impl Diag {
    pub(crate) fn active(
        tier1: mpsc::UnboundedSender<Rec>,
        stderr: Arc<StderrQueue>,
        stderr_mode: StderrMode,
    ) -> Self {
        Self {
            inner: Some(Arc::new(Inner {
                tier1,
                stderr,
                stderr_mode,
            })),
        }
    }

    /// The no-op handle used when diagnostics are off.
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    pub fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// Tier-1 record: lifecycle/health/update - can never be dropped by
    /// stderr volume. `send` on an unbounded channel only fails when
    /// the writer is gone (shutdown), which is fine: nothing to save to.
    pub fn record(&self, rec: Rec) {
        if let Some(inner) = &self.inner {
            let _ = inner.tier1.send(rec);
        }
    }

    /// Build and send a tier-1 record in one call.
    pub fn event(&self, kind: &'static str, generation: Option<u64>, fields: Map<String, Value>) {
        if self.inner.is_some() {
            self.record(Rec {
                kind,
                generation,
                source: "host",
                fields,
            });
        }
    }

    /// Tier-2 stderr line: redacted per the configured mode, bounded,
    /// drop-oldest. `stderr: off` records nothing.
    pub fn stderr_line(&self, generation: Option<u64>, line: &str) {
        let Some(inner) = &self.inner else { return };
        match inner.stderr_mode {
            StderrMode::Off => {}
            StderrMode::Redacted => self.push_stderr(inner, generation, redact_line(line)),
            StderrMode::Full => self.push_stderr(inner, generation, line.to_string()),
        }
    }

    fn push_stderr(&self, inner: &Arc<Inner>, generation: Option<u64>, line: String) {
        let mut fields = Map::new();
        fields.insert("line".into(), Value::String(line));
        fields.insert("attribution".into(), Value::String("unattributed".into()));
        inner.stderr.push(Rec {
            kind: "stderr",
            generation,
            source: "host",
            fields,
        });
    }
}

// ---- eprintln routing ------------------------------------------------------

/// The process-wide handle for the plugin's own `eprintln!` diagnostics
/// (decision 0015 section 1: host eprintln output is recorded through
/// the same writer). Set once at plugin init; before that, notes are
/// console-only exactly as they were before this feature existed.
static NOTE_DIAG: OnceLock<Diag> = OnceLock::new();

/// Test-visible alias: integration binaries are separate processes, so
/// the first-wins OnceLock semantics are safe to exercise there.
#[doc(hidden)]
pub fn set_note_diag_for_test(diag: Diag) {
    set_note_diag(diag);
}

pub(crate) fn set_note_diag(diag: Diag) {
    // First writer wins: tests re-entering init in one process must not
    // flip the routing target mid-flight.
    let _ = NOTE_DIAG.set(diag);
}

/// Console output exactly as `eprintln!`, plus a copy into the
/// diagnostics log when a writer is live. Use for the plugin's own
/// diagnostics, never for payload-bearing output.
pub fn diag_note(msg: &str) {
    eprintln!("{msg}");
    if let Some(diag) = NOTE_DIAG.get() {
        let mut fields = Map::new();
        fields.insert("line".into(), Value::String(msg.to_string()));
        diag.event("note", None, fields);
    }
}

/// Update events (decision 0015 section 1) ride the same process-wide
/// writer as note routing: the update gate is a singleton per app, so a
/// global tap is exactly as correct as threading the handle through.
/// `source` stays `host`; the kind namespace is `update_*`.
pub fn update_event(kind: &'static str, fields: Map<String, Value>) {
    if let Some(diag) = NOTE_DIAG.get() {
        diag.event(kind, None, fields);
    }
}

/// One scalar field shorthand for update events.
pub fn update_kv(kind: &'static str, key: &str, value: impl Into<Value>) {
    let mut fields = Map::new();
    fields.insert(key.to_string(), value.into());
    update_event(kind, fields);
}

/// The crate-internal macro mirroring eprintln usage.
#[macro_export]
macro_rules! diag_eprintln {
    ($($arg:tt)*) => {{
        let msg = format!($($arg)*);
        $crate::diagnostics::diag_note(&msg);
    }};
}
