//! Release diagnostics storage (decision 0015 sections 1, 2 and 5).
//! Producers serialize complete JSON lines and enqueue them. A dedicated
//! writer task is the only code that opens the log, batches records,
//! rotates shards and imports the watchdog log.

use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{oneshot, Notify};

pub mod bundle;
pub mod hidden;
pub mod redact;

pub const EVENTS_FILE: &str = "events.jsonl";
pub const UPWATCH_FILE: &str = "upwatch.jsonl";
pub const LOCK_FILE: &str = "writer.lock";
pub const UPWATCH_OFFSET_FILE: &str = "upwatch.offset";
pub const STDERR_QUEUE_CAPACITY: usize = 512;
pub const BATCH_RECORDS: usize = 256;
pub const BATCH_BYTES: usize = 256 * 1024;
pub const BATCH_WAIT: Duration = Duration::from_millis(250);

// The decision names the default and says the range is small but does not
// print endpoints. These keep typos small while allowing incident logs.
pub const MAX_BYTES_MIN: u64 = 64 * 1024;
pub const MAX_BYTES_MAX: u64 = 16 * 1024 * 1024;
pub const RETAINED_MIN: u64 = 1;
pub const RETAINED_MAX: u64 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StderrMode {
    #[default]
    Redacted,
    Off,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsConfig {
    pub enabled: bool,
    pub stderr: StderrMode,
    pub max_bytes: u64,
    pub retained_files: u64,
    pub app_events: bool,
}

impl<'de> Deserialize<'de> for DiagnosticsConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Self::from_json(&value).map_err(serde::de::Error::custom)
    }
}

impl DiagnosticsConfig {
    /// Strict plugin-conf parser. Every error names the diagnostics key so
    /// Tauri's startup failure is actionable instead of a bare type mismatch.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "diagnostics must be an object".to_string())?;
        let mut out = Self::default();
        for (key, v) in obj {
            match key.as_str() {
                "enabled" => {
                    out.enabled = v
                        .as_bool()
                        .ok_or_else(|| "diagnostics.enabled must be a boolean".to_string())?;
                }
                "stderr" => {
                    out.stderr = match v.as_str() {
                        Some("redacted") => StderrMode::Redacted,
                        Some("off") => StderrMode::Off,
                        Some("full") => StderrMode::Full,
                        _ => {
                            return Err(
                                "diagnostics.stderr must be one of redacted, off, full".into()
                            )
                        }
                    };
                }
                "maxBytes" => {
                    out.max_bytes = v.as_u64().ok_or_else(|| {
                        "diagnostics.maxBytes must be a non-negative integer".to_string()
                    })?;
                }
                "retainedFiles" => {
                    out.retained_files = v.as_u64().ok_or_else(|| {
                        "diagnostics.retainedFiles must be a non-negative integer".to_string()
                    })?;
                }
                "appEvents" => {
                    out.app_events = v
                        .as_bool()
                        .ok_or_else(|| "diagnostics.appEvents must be a boolean".to_string())?;
                }
                other => return Err(format!("unknown key diagnostics.{other}")),
            }
        }
        Ok(out)
    }
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stderr: StderrMode::Redacted,
            max_bytes: 1024 * 1024,
            retained_files: 1,
            app_events: true,
        }
    }
}

impl DiagnosticsConfig {
    pub fn clamped(mut self) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        if self.max_bytes < MAX_BYTES_MIN || self.max_bytes > MAX_BYTES_MAX {
            warnings.push(format!(
                "diagnostics.maxBytes={} outside {MAX_BYTES_MIN}..={MAX_BYTES_MAX} - clamped",
                self.max_bytes
            ));
            self.max_bytes = self.max_bytes.clamp(MAX_BYTES_MIN, MAX_BYTES_MAX);
        }
        if self.retained_files < RETAINED_MIN || self.retained_files > RETAINED_MAX {
            warnings.push(format!(
                "diagnostics.retainedFiles={} outside {RETAINED_MIN}..={RETAINED_MAX} - clamped",
                self.retained_files
            ));
            self.retained_files = self.retained_files.clamp(RETAINED_MIN, RETAINED_MAX);
        }
        (self, warnings)
    }
}

#[derive(Debug)]
enum Item {
    Record { line: String, stderr: bool },
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

#[derive(Debug, Default)]
struct Intake {
    queue: VecDeque<Item>,
    stderr_records: usize,
    dropped_stderr: u64,
}

#[derive(Debug)]
struct Shared {
    intake: Mutex<Intake>,
    notify: Notify,
    seq: AtomicU64,
    failures: AtomicU64,
    failure_reported: AtomicBool,
    enabled: bool,
    stderr: StderrMode,
    app_events: bool,
    /// Runtime-relayed lines already recorded before their plain fan-out
    /// event reaches the builder pump. The pump consumes one mark so the
    /// same line is not written again as an unattributed fd line. This is
    /// bookkeeping for the fan-out path, bounded independently of the
    /// decision-0015 fatal-mirror time-window dedupe in the supervisor.
    runtime_stderr_marks: Mutex<std::collections::VecDeque<(Option<u64>, String)>>,
    dir: PathBuf,
    app_data_dir: PathBuf,
    session_bundles: Mutex<HashSet<PathBuf>>,
}

/// Cloneable producer handle. It never touches the filesystem.
#[derive(Clone, Debug)]
pub struct Diagnostics {
    shared: Arc<Shared>,
}

/// The dedicated writer future. The caller spawns it on the host runtime.
pub struct DiagnosticsWriter {
    dir: PathBuf,
    app_data_dir: PathBuf,
    config: DiagnosticsConfig,
    shared: Arc<Shared>,
    rotation_dropped_records: u64,
}

pub fn start(app_data_dir: PathBuf, config: DiagnosticsConfig) -> (Diagnostics, DiagnosticsWriter) {
    let enabled = config.enabled;
    let stderr = config.stderr;
    let app_events = config.app_events;
    let dir = app_data_dir.join("diagnostics");
    let shared = Arc::new(Shared {
        intake: Mutex::new(Intake::default()),
        notify: Notify::new(),
        seq: AtomicU64::new(0),
        failures: AtomicU64::new(0),
        failure_reported: AtomicBool::new(false),
        enabled,
        stderr,
        app_events,
        runtime_stderr_marks: Mutex::new(std::collections::VecDeque::new()),
        dir: dir.clone(),
        app_data_dir: app_data_dir.clone(),
        session_bundles: Mutex::new(HashSet::new()),
    });
    (
        Diagnostics {
            shared: shared.clone(),
        },
        DiagnosticsWriter {
            dir,
            app_data_dir,
            config,
            shared,
            rotation_dropped_records: 0,
        },
    )
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

// Compact civil-from-days conversion; avoids a date-time dependency for
// one RFC3339 timestamp.
fn timestamp() -> String {
    let ms = unix_ms();
    let secs = (ms / 1000) as u64;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60,
        ms % 1000
    )
}

fn object_with_fields(
    seq: u64,
    source: &str,
    kind: &str,
    generation: Option<u64>,
    fields: Value,
) -> String {
    let mut obj = Map::new();
    obj.insert("v".into(), json!(1));
    obj.insert("at".into(), json!(timestamp()));
    obj.insert("seq".into(), json!(seq));
    obj.insert("source".into(), json!(source));
    obj.insert("kind".into(), json!(kind));
    if let Some(g) = generation {
        obj.insert("generation".into(), json!(g));
    }
    if let Value::Object(extra) = fields {
        obj.extend(extra);
    }
    serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into()) + "\n"
}

impl Diagnostics {
    pub fn enabled(&self) -> bool {
        self.shared.enabled
    }

    pub fn failure_count(&self) -> u64 {
        self.shared.failures.load(Ordering::Relaxed)
    }

    /// Control-tier record: lifecycle, health, readiness and updates.
    /// This tier is never evicted by stderr volume.
    pub fn record(&self, source: &str, kind: &str, generation: Option<u64>, fields: Value) {
        if !self.shared.enabled {
            return;
        }
        let seq = self.shared.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let line = object_with_fields(seq, source, kind, generation, fields);
        self.push(Item::Record {
            line,
            stderr: false,
        });
    }

    pub fn host(&self, kind: &str, generation: Option<u64>, fields: Value) {
        self.record("host", kind, generation, fields);
    }

    /// Bounded stderr tier. A full queue evicts the oldest stderr record,
    /// never a control record. This is the host-observed fd form.
    pub fn stderr(&self, generation: Option<u64>, line: &str) {
        let mut marks = self.shared.runtime_stderr_marks.lock().unwrap();
        if let Some(pos) = marks
            .iter()
            .position(|(g, l)| *g == generation && l == line)
        {
            marks.remove(pos);
            return;
        }
        drop(marks);
        self.stderr_record("host", generation, line, None, "stderr");
    }

    /// Runtime-relayed Python stderr. A call id supplied by the runtime's
    /// contextvars is the only `certain` attribution; everything else stays
    /// honestly unattributed.
    pub fn stderr_runtime(&self, generation: Option<u64>, line: &str, call_id: Option<u64>) {
        let mut marks = self.shared.runtime_stderr_marks.lock().unwrap();
        if marks.len() >= 1024 {
            marks.pop_front();
        }
        marks.push_back((generation, line.to_string()));
        drop(marks);
        self.stderr_record("runtime", generation, line, call_id, "stderr");
    }

    /// A call-boundary exception traceback. It is diagnostic evidence only:
    /// never the visible stderr fan-out, dev terminal, or inspector stderr pane.
    pub fn exception(&self, generation: Option<u64>, line: &str, call_id: Option<u64>) {
        self.stderr_record("runtime", generation, line, call_id, "exception");
    }

    fn stderr_record(
        &self,
        source: &str,
        generation: Option<u64>,
        line: &str,
        call_id: Option<u64>,
        kind: &str,
    ) {
        if !self.shared.enabled || self.shared.stderr == StderrMode::Off {
            return;
        }
        let line = if self.shared.stderr == StderrMode::Redacted {
            redact::redact(line)
        } else {
            line.to_string()
        };
        let mut fields = json!({
            "line": line,
            "attribution": if call_id.is_some() { "certain" } else { "unattributed" },
        });
        if let Some(id) = call_id {
            fields["call_id"] = json!(id);
        }
        let seq = self.shared.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let line = object_with_fields(seq, source, kind, generation, fields);
        self.push(Item::Record { line, stderr: true });
    }

    /// An app-defined diagnostic event. `appEvents` gates exactly this
    /// source; host lifecycle and stderr recording are unaffected.
    pub fn app_event(&self, generation: Option<u64>, name: &str, fields: &Value) {
        if !self.shared.enabled || !self.shared.app_events {
            return;
        }
        self.record(
            "app",
            "diagnostic",
            generation,
            json!({"name": name, "fields": fields}),
        );
    }

    fn push(&self, item: Item) {
        let mut intake = self.shared.intake.lock().unwrap();
        if matches!(item, Item::Record { stderr: true, .. }) {
            if intake.stderr_records >= STDERR_QUEUE_CAPACITY {
                if let Some(pos) = intake
                    .queue
                    .iter()
                    .position(|it| matches!(it, Item::Record { stderr: true, .. }))
                {
                    intake.queue.remove(pos);
                    intake.stderr_records -= 1;
                    intake.dropped_stderr += 1;
                }
            }
            intake.stderr_records += 1;
        }
        intake.queue.push_back(item);
        drop(intake);
        self.shared.notify.notify_one();
    }

    /// The diagnostics directory this handle writes to.
    pub fn dir(&self) -> PathBuf {
        self.shared.dir.clone()
    }

    /// The app's data directory, parent of the diagnostics directory.
    pub fn app_data_dir(&self) -> PathBuf {
        self.shared.app_data_dir.clone()
    }

    /// Storage-time stderr redaction mode from configuration.
    pub fn stderr_mode(&self) -> StderrMode {
        self.shared.stderr
    }

    /// Remember a bundle path created by this host process. reveal() is
    /// deliberately limited to this set.
    pub fn remember_bundle(&self, path: &Path) {
        let normalized = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.shared
            .session_bundles
            .lock()
            .unwrap()
            .insert(normalized);
    }

    /// Whether path is one of the bundle files created by this host process.
    pub fn is_session_bundle(&self, path: &Path) -> bool {
        let normalized = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let set = self.shared.session_bundles.lock().unwrap();
        if set.contains(&normalized) {
            return true;
        }
        #[cfg(windows)]
        {
            let needle = normalized.to_string_lossy().to_lowercase();
            set.iter()
                .any(|p| p.to_string_lossy().to_lowercase() == needle)
        }
        #[cfg(not(windows))]
        false
    }

    /// The one evidence line allowed when routine diagnostics are disabled:
    /// a failed export attempt itself. This append is best-effort and local.
    pub fn export_error_evidence(&self, message: &str) {
        let seq = self.shared.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let record = serde_json::json!({
            "v": 1,
            "at": bundle::rfc3339_now(),
            "source": "host",
            "kind": "diagnostics",
            "seq": seq,
            "event": "export_error",
            "message": redact::redact(message),
        });
        if let Ok(mut line) = serde_json::to_string(&record) {
            line.push('\n');
            let _ = std::fs::create_dir_all(&self.shared.dir);
            let _ = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.shared.dir.join(EVENTS_FILE))
                .and_then(|mut f| f.write_all(line.as_bytes()));
        }
    }

    pub async fn flush(&self) {
        if !self.shared.enabled {
            return;
        }
        let (tx, rx) = oneshot::channel();
        self.push(Item::Flush(tx));
        let _ = rx.await;
    }

    pub async fn shutdown(&self) {
        if !self.shared.enabled {
            return;
        }
        let (tx, rx) = oneshot::channel();
        self.push(Item::Shutdown(tx));
        let _ = rx.await;
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    unsafe {
        libc::kill(pid as i32, 0) == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let alive = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE as u32;
        CloseHandle(h);
        alive
    }
}

struct LockGuard(PathBuf);
impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn acquire_rotation_lock(dir: &Path) -> io::Result<Option<LockGuard>> {
    let path = dir.join(LOCK_FILE);
    for attempt in 0..2 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                let body = json!({"pid": std::process::id(), "bootTime": unix_ms()});
                let _ = f.write_all(body.to_string().as_bytes());
                return Ok(Some(LockGuard(path)));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let live = fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v.get("pid").and_then(Value::as_u64))
                    .is_some_and(|pid| pid as u32 != std::process::id() && pid_alive(pid as u32));
                if live {
                    return Ok(None);
                }
                let _ = fs::remove_file(&path);
                if attempt == 1 {
                    return Ok(None);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

fn rotate_locked(dir: &Path, retained: u64) -> io::Result<()> {
    for idx in (1..retained).rev() {
        let from = dir.join(format!("events.{idx}.jsonl"));
        let to = dir.join(format!("events.{}.jsonl", idx + 1));
        if from.exists() {
            let _ = fs::remove_file(&to);
            fs::rename(&from, &to)?;
        }
    }
    let first = dir.join("events.1.jsonl");
    let _ = fs::remove_file(&first);
    fs::rename(dir.join(EVENTS_FILE), first)
}

fn try_rotate(dir: &Path, retained: u64) -> io::Result<bool> {
    let Some(_guard) = acquire_rotation_lock(dir)? else {
        return Ok(false);
    };
    rotate_locked(dir, retained)?;
    Ok(true)
}

#[derive(Debug, Default)]
struct BatchWriteOutcome {
    dropped: bool,
    rotation_succeeded: bool,
    rotation_unavailable: bool,
    marker_written: bool,
}

fn write_batch(
    dir: &Path,
    config: &DiagnosticsConfig,
    batch: &[String],
    recovery_marker: Option<&str>,
) -> io::Result<BatchWriteOutcome> {
    if batch.is_empty() {
        return Ok(BatchWriteOutcome::default());
    }
    fs::create_dir_all(dir)?;
    let bytes: usize = batch.iter().map(String::len).sum();
    let current = dir.join(EVENTS_FILE);
    let mut len = fs::metadata(&current).map(|m| m.len()).unwrap_or(0);
    let mut outcome = BatchWriteOutcome::default();
    if len > 0 && len + bytes as u64 > config.max_bytes {
        // A live other process or a Windows-open file can refuse rotation.
        // Appending meanwhile is deliberate, but only up to the hard ceiling.
        match try_rotate(dir, config.retained_files) {
            Ok(true) => {
                outcome.rotation_succeeded = true;
                len = 0;
            }
            Ok(false) | Err(_) => outcome.rotation_unavailable = true,
        }
    }
    let hard_ceiling = config.max_bytes.saturating_mul(2);
    if outcome.rotation_unavailable && len + bytes as u64 > hard_ceiling {
        outcome.dropped = true;
        return Ok(outcome);
    }

    let mut payload = String::with_capacity(bytes + recovery_marker.map_or(0, str::len));
    if outcome.rotation_succeeded {
        if let Some(marker) = recovery_marker {
            payload.push_str(marker);
            outcome.marker_written = true;
        }
    }
    for line in batch {
        payload.push_str(line);
    }
    let mut f = OpenOptions::new().create(true).append(true).open(current)?;
    f.write_all(payload.as_bytes())?;
    f.flush()?;
    Ok(outcome)
}

/// Torn-line tolerant JSONL reader shared by tests now and the CLI in PR 4.
/// Undecodable or non-object lines are skipped.
pub fn read_jsonl_lossy_bytes(bytes: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    for part in bytes.split_inclusive(|b| *b == b'\n') {
        if !part.ends_with(b"\n") {
            continue;
        }
        let part = &part[..part.len() - 1];
        if part.is_empty() {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(part) {
            if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(s) {
                out.push(v);
            }
        }
    }
    out
}

pub fn read_jsonl_lossy(path: &Path) -> Vec<Value> {
    read_jsonl_lossy_bytes(&fs::read(path).unwrap_or_default())
}

fn import_upwatch(app_data_dir: &Path, diag_dir: &Path, seq: &AtomicU64) -> io::Result<()> {
    let source = app_data_dir
        .join(crate::update::STATE_SUBDIR)
        .join("upwatch.log");
    let Ok(bytes) = fs::read(&source) else {
        return Ok(());
    };
    let offset_path = diag_dir.join(UPWATCH_OFFSET_FILE);
    let mut offset = fs::read_to_string(&offset_path)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    if offset > bytes.len() {
        offset = 0;
    }
    let tail = &bytes[offset..];
    let Some(complete) = tail.iter().rposition(|b| *b == b'\n').map(|p| p + 1) else {
        return Ok(());
    };
    let mut lines = Vec::new();
    for raw in tail[..complete].split(|b| *b == b'\n') {
        if raw.is_empty() {
            continue;
        }
        let text = redact::redact(&String::from_utf8_lossy(raw));
        let n = seq.fetch_add(1, Ordering::Relaxed) + 1;
        lines.push(object_with_fields(
            n,
            "upwatch",
            "upwatch",
            None,
            json!({"line": text}),
        ));
    }
    if lines.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(diag_dir)?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(diag_dir.join(UPWATCH_FILE))?;
    f.write_all(lines.concat().as_bytes())?;
    f.flush()?;
    fs::write(offset_path, (offset + complete).to_string())
}

impl DiagnosticsWriter {
    pub async fn run(mut self) {
        if !self.shared.enabled {
            return;
        }
        let app_data_dir = self.app_data_dir.clone();
        let dir = self.dir.clone();
        let shared = self.shared.clone();
        match tokio::task::spawn_blocking(move || import_upwatch(&app_data_dir, &dir, &shared.seq))
            .await
        {
            Ok(Err(e)) => self.note_failure("upwatch import", e),
            Err(e) => self.note_failure("upwatch import", io::Error::other(e)),
            Ok(Ok(())) => {}
        }
        let mut batch: Vec<String> = Vec::new();
        let mut batch_bytes = 0usize;
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            let mut flush_tx = None;
            let mut shutdown_tx = None;
            {
                let mut intake = self.shared.intake.lock().unwrap();
                while let Some(item) = intake.queue.pop_front() {
                    match item {
                        Item::Record { line, stderr } => {
                            if stderr {
                                intake.stderr_records = intake.stderr_records.saturating_sub(1);
                            }
                            if batch.is_empty() {
                                deadline = Some(tokio::time::Instant::now() + BATCH_WAIT);
                            }
                            batch_bytes += line.len();
                            batch.push(line);
                        }
                        Item::Flush(tx) => {
                            flush_tx = Some(tx);
                            break;
                        }
                        Item::Shutdown(tx) => {
                            shutdown_tx = Some(tx);
                            break;
                        }
                    }
                }
                if intake.dropped_stderr > 0 {
                    let dropped = std::mem::take(&mut intake.dropped_stderr);
                    let seq = self.shared.seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let marker = object_with_fields(
                        seq,
                        "host",
                        "stderr",
                        None,
                        json!({
                            "line": format!("[dropped {dropped} stderr lines]"),
                            "dropped": dropped,
                            "attribution": "unattributed"
                        }),
                    );
                    if batch.is_empty() {
                        deadline = Some(tokio::time::Instant::now() + BATCH_WAIT);
                    }
                    batch_bytes += marker.len();
                    batch.push(marker);
                }
            }
            let full = batch.len() >= BATCH_RECORDS || batch_bytes >= BATCH_BYTES;
            let aged = deadline.is_some_and(|d| tokio::time::Instant::now() >= d);
            let must_write = full || aged || flush_tx.is_some() || shutdown_tx.is_some();
            if !batch.is_empty() && must_write {
                self.write(std::mem::take(&mut batch)).await;
                batch_bytes = 0;
                deadline = None;
            }
            if let Some(tx) = flush_tx {
                let _ = tx.send(());
                continue;
            }
            if let Some(tx) = shutdown_tx {
                let _ = tx.send(());
                return;
            }
            if batch.is_empty() {
                self.shared.notify.notified().await;
            } else {
                let d = deadline.unwrap();
                tokio::select! {
                    _ = self.shared.notify.notified() => {}
                    _ = tokio::time::sleep_until(d) => {}
                }
            }
        }
    }

    async fn write(&mut self, batch: Vec<String>) {
        let record_count = batch.len() as u64;
        let recovery_marker = (self.rotation_dropped_records > 0).then(|| {
            let seq = self.shared.seq.fetch_add(1, Ordering::Relaxed) + 1;
            object_with_fields(
                seq,
                "host",
                "diagnostics",
                None,
                json!({
                    "event": "rotation_dropped",
                    "line": format!(
                        "[diagnostics: {} records dropped, rotation unavailable]",
                        self.rotation_dropped_records
                    ),
                    "dropped": self.rotation_dropped_records,
                }),
            )
        });
        let dir = self.dir.clone();
        let config = self.config.clone();
        let result = tokio::task::spawn_blocking(move || {
            write_batch(&dir, &config, &batch, recovery_marker.as_deref())
        })
        .await;
        match result {
            Ok(Ok(outcome)) => {
                if outcome.dropped {
                    self.rotation_dropped_records += record_count;
                    self.shared.failures.fetch_add(1, Ordering::Relaxed);
                }
                if outcome.marker_written {
                    self.rotation_dropped_records = 0;
                }
            }
            Ok(Err(e)) => self.note_failure("write", e),
            Err(e) => self.note_failure("write", io::Error::other(e)),
        }
    }

    fn note_failure(&self, what: &str, e: io::Error) {
        self.shared.failures.fetch_add(1, Ordering::Relaxed);
        if !self.shared.failure_reported.swap(true, Ordering::Relaxed) {
            eprintln!("pylair: diagnostics {what} failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pylair-diag-test-{}-{}-{}",
            name,
            std::process::id(),
            unix_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn config_defaults_and_clamps() {
        let c = DiagnosticsConfig::default();
        assert!(c.enabled);
        assert_eq!(c.stderr, StderrMode::Redacted);
        assert_eq!(c.max_bytes, 1024 * 1024);
        let (c, w) = DiagnosticsConfig {
            max_bytes: 1,
            retained_files: 99,
            ..Default::default()
        }
        .clamped();
        assert_eq!(c.max_bytes, MAX_BYTES_MIN);
        assert_eq!(c.retained_files, RETAINED_MAX);
        assert_eq!(w.len(), 2);
    }

    #[test]
    fn schema_and_lossy_reader() {
        let line = object_with_fields(7, "host", "state", Some(2), json!({"to":"ready"}));
        assert!(line.ends_with('\n'));
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["v"], 1);
        assert_eq!(v["seq"], 7);
        assert_eq!(v["source"], "host");
        assert_eq!(v["kind"], "state");
        assert_eq!(v["generation"], 2);
        assert!(v["at"].as_str().unwrap().ends_with('Z'));
        let mut bytes = line.into_bytes();
        bytes.extend_from_slice(b"{\"bad\":");
        let rows = read_jsonl_lossy_bytes(&bytes);
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn batching_thresholds_and_shutdown_flush() {
        let dir = tmp("batch");
        let (d, w) = start(dir.clone(), DiagnosticsConfig::default());
        let writer = tokio::spawn(w.run());
        for i in 0..260 {
            d.host("test", None, json!({"i": i}));
        }
        d.flush().await;
        assert_eq!(
            read_jsonl_lossy(&dir.join("diagnostics").join(EVENTS_FILE)).len(),
            260
        );
        d.host("tail", None, json!({}));
        d.shutdown().await;
        writer.await.unwrap();
        assert_eq!(
            read_jsonl_lossy(&dir.join("diagnostics").join(EVENTS_FILE)).len(),
            261
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stderr_flood_never_drops_control_records() {
        let dir = tmp("tiers");
        let (d, w) = start(dir.clone(), DiagnosticsConfig::default());
        let writer = tokio::spawn(w.run());
        for i in 0..600 {
            d.stderr(None, &format!("line-{i}"));
        }
        d.host("lifecycle", None, json!({"event":"kept"}));
        d.shutdown().await;
        writer.await.unwrap();
        let rows = read_jsonl_lossy(&dir.join("diagnostics").join(EVENTS_FILE));
        assert!(rows.iter().any(|v| v["kind"] == "lifecycle"));
        assert!(rows
            .iter()
            .any(|v| { v["line"].as_str().is_some_and(|s| s.contains("[dropped ")) }));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rotation_replaces_old_shard() {
        let dir = tmp("rotate");
        let cfg = DiagnosticsConfig {
            max_bytes: MAX_BYTES_MIN,
            retained_files: 1,
            ..Default::default()
        };
        let (d, w) = start(dir.clone(), cfg);
        let writer = tokio::spawn(w.run());
        let long = "x".repeat(2048);
        for _ in 0..40 {
            d.stderr(None, &long);
        }
        d.flush().await;
        for _ in 0..40 {
            d.stderr(None, &long);
        }
        d.shutdown().await;
        writer.await.unwrap();
        assert!(dir.join("diagnostics").join(EVENTS_FILE).exists());
        assert!(dir.join("diagnostics").join("events.1.jsonl").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_lock_is_taken_over() {
        let dir = tmp("lock");
        fs::write(dir.join(EVENTS_FILE), "old\n").unwrap();
        fs::write(dir.join(LOCK_FILE), "{\"pid\":1073741824}").unwrap();
        assert!(try_rotate(&dir, 1).unwrap());
        assert!(dir.join("events.1.jsonl").exists());
        assert!(!dir.join(LOCK_FILE).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stderr_modes() {
        let dir = tmp("modes");
        let (d, w) = start(
            dir.clone(),
            DiagnosticsConfig {
                stderr: StderrMode::Off,
                ..Default::default()
            },
        );
        let writer = tokio::spawn(w.run());
        d.stderr(None, "password=hunter2");
        d.shutdown().await;
        writer.await.unwrap();
        assert!(read_jsonl_lossy(&dir.join("diagnostics").join(EVENTS_FILE)).is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn upwatch_import_is_idempotent() {
        let dir = tmp("upwatch");
        let upd = dir.join(crate::update::STATE_SUBDIR);
        fs::create_dir_all(&upd).unwrap();
        fs::write(upd.join("upwatch.log"), "first\nsecond\n").unwrap();
        let (d, w) = start(dir.clone(), DiagnosticsConfig::default());
        let writer = tokio::spawn(w.run());
        d.shutdown().await;
        writer.await.unwrap();
        assert_eq!(
            read_jsonl_lossy(&dir.join("diagnostics").join(UPWATCH_FILE)).len(),
            2
        );
        let (d, w) = start(dir.clone(), DiagnosticsConfig::default());
        let writer = tokio::spawn(w.run());
        d.shutdown().await;
        writer.await.unwrap();
        assert_eq!(
            read_jsonl_lossy(&dir.join("diagnostics").join(UPWATCH_FILE)).len(),
            2
        );
        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    fn config_errors_name_the_key() {
        let unknown = serde_json::from_str::<DiagnosticsConfig>(r#"{"bogus":true}"#)
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("diagnostics.bogus"), "{unknown}");
        let bad_enabled = serde_json::from_str::<DiagnosticsConfig>(r#"{"enabled":1}"#)
            .unwrap_err()
            .to_string();
        assert!(bad_enabled.contains("diagnostics.enabled"), "{bad_enabled}");
        let bad_stderr = serde_json::from_str::<DiagnosticsConfig>(r#"{"stderr":"everything"}"#)
            .unwrap_err()
            .to_string();
        assert!(bad_stderr.contains("diagnostics.stderr"), "{bad_stderr}");
    }

    #[tokio::test]
    async fn byte_threshold_flushes_without_an_explicit_flush() {
        let dir = tmp("bytes");
        let (d, w) = start(dir.clone(), DiagnosticsConfig::default());
        let writer = tokio::spawn(w.run());
        let large = "x".repeat(BATCH_BYTES);
        d.stderr(None, &large);
        let path = dir.join("diagnostics").join(EVENTS_FILE);
        tokio::time::timeout(Duration::from_secs(2), async {
            while read_jsonl_lossy(&path).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("full byte batch did not flush without an explicit flush");
        d.shutdown().await;
        writer.await.unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn oldest_record_flushes_after_250ms() {
        let dir = tmp("timer");
        let (d, w) = start(dir.clone(), DiagnosticsConfig::default());
        let writer = tokio::spawn(w.run());
        d.host("timed", None, json!({}));
        let path = dir.join("diagnostics").join(EVENTS_FILE);
        tokio::time::timeout(Duration::from_secs(2), async {
            while read_jsonl_lossy(&path).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("oldest record did not flush at the batching deadline");
        d.shutdown().await;
        writer.await.unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn writer_failure_is_counted_and_does_not_fail_producers() {
        let file = tmp("failure").join("not-a-dir");
        fs::write(&file, "x").unwrap();
        let (d, w) = start(file, DiagnosticsConfig::default());
        let writer = tokio::spawn(w.run());
        d.host("kept-going", None, json!({}));
        d.flush().await;
        assert!(d.failure_count() >= 1);
        d.shutdown().await;
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn app_events_are_gated_by_config_and_runtime_stderr_is_certain() {
        let dir = tmp("app-events");
        let (d, w) = start(
            dir.clone(),
            DiagnosticsConfig {
                app_events: false,
                ..Default::default()
            },
        );
        let writer = tokio::spawn(w.run());
        d.app_event(Some(1), "model.load", &json!({"ok": true}));
        d.stderr_runtime(Some(1), "runtime line", Some(42));
        d.shutdown().await;
        writer.await.unwrap();
        let rows = read_jsonl_lossy(&dir.join("diagnostics").join(EVENTS_FILE));
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["kind"], "stderr");
        assert_eq!(rows[0]["source"], "runtime");
        assert_eq!(rows[0]["attribution"], "certain");
        assert_eq!(rows[0]["call_id"], 42);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn full_stderr_skips_redaction() {
        let dir = tmp("full");
        let (d, w) = start(
            dir.clone(),
            DiagnosticsConfig {
                stderr: StderrMode::Full,
                ..Default::default()
            },
        );
        let writer = tokio::spawn(w.run());
        d.stderr(None, "password=hunter2");
        d.shutdown().await;
        writer.await.unwrap();
        let rows = read_jsonl_lossy(&dir.join("diagnostics").join(EVENTS_FILE));
        assert_eq!(rows[0]["line"], "password=hunter2");
        let _ = fs::remove_dir_all(dir);
    }

    fn spawn_live_child() -> std::process::Child {
        for program in ["python3", "python"] {
            if let Ok(child) = std::process::Command::new(program)
                .arg("-c")
                .arg("import time; time.sleep(30)")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                return child;
            }
        }
        panic!("python is required for the live-lock diagnostics test");
    }

    #[tokio::test]
    async fn rotation_unavailable_drops_at_hard_ceiling_and_marks_recovery() {
        let dir = tmp("rotation-blocked");
        let diag_dir = dir.join("diagnostics");
        fs::create_dir_all(&diag_dir).unwrap();
        fs::write(diag_dir.join(EVENTS_FILE), "x".repeat(119) + "\n").unwrap();
        let mut child = spawn_live_child();
        fs::write(
            diag_dir.join(LOCK_FILE),
            json!({"pid": child.id(), "bootTime": unix_ms()}).to_string(),
        )
        .unwrap();
        let (d, w) = start(
            dir.clone(),
            DiagnosticsConfig {
                max_bytes: 100,
                ..Default::default()
            },
        );
        let writer = tokio::spawn(w.run());
        d.host("dropped-one", None, json!({}));
        d.flush().await;
        assert_eq!(d.failure_count(), 1);
        assert_eq!(fs::metadata(diag_dir.join(EVENTS_FILE)).unwrap().len(), 120);

        child.kill().unwrap();
        child.wait().unwrap();
        d.host("after-recovery", None, json!({}));
        d.flush().await;
        let rows = read_jsonl_lossy(&diag_dir.join(EVENTS_FILE));
        assert!(rows
            .iter()
            .any(|v| { v["line"] == "[diagnostics: 1 records dropped, rotation unavailable]" }));
        assert!(rows.iter().any(|v| v["kind"] == "after-recovery"));
        d.shutdown().await;
        writer.await.unwrap();
        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    fn reveal_registration_refuses_paths_the_host_did_not_create() {
        let dir = tmp("reveal-gate");
        let (d, _writer) = start(dir, DiagnosticsConfig::default());
        let foreign =
            std::env::temp_dir().join(format!("pylair-foreign-{}-reveal.json", std::process::id()));
        fs::write(&foreign, "{}").unwrap();
        assert!(!d.is_session_bundle(&foreign));
        let owned =
            std::env::temp_dir().join(format!("pylair-owned-{}-reveal.json", std::process::id()));
        fs::write(&owned, "{}").unwrap();
        d.remember_bundle(&owned);
        assert!(d.is_session_bundle(&owned));
        assert!(!d.is_session_bundle(&foreign));
        let _ = fs::remove_file(foreign);
        let _ = fs::remove_file(owned);
    }
}
