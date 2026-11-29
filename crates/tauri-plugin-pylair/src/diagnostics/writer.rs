//! The diagnostics writer task: the only component that touches the
//! files. Open-append-close per batch (never a handle held across
//! batches - Windows rotation and update replacement demand it), flush
//! at 256 records / 256 KiB / 250 ms / shutdown, byte-capped rotation
//! guarded by `writer.lock`, and the upwatch.log import. Every failure
//! is swallowed after one eprintln plus a counter: diagnostics must
//! never fail or slow the app.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use super::intake::{Rec, StderrQueue};
use super::timefmt::now_rfc3339;
use super::DiagnosticsConfig;

pub const EVENTS_FILE: &str = "events.jsonl";
pub const UPWATCH_FILE: &str = "upwatch.jsonl";
pub const LOCK_FILE: &str = "writer.lock";
const IMPORT_OFFSET_FILE: &str = "upwatch.import.json";

const FLUSH_RECORDS: usize = 256;
const FLUSH_BYTES: usize = 256 * 1024;
const FLUSH_WAIT: Duration = Duration::from_millis(250);

/// Everything the writer task needs. Constructed by [`crate::diagnostics::start`].
pub struct WriterTask {
    dir: PathBuf,
    updater_state: Option<PathBuf>,
    cfg: DiagnosticsConfig,
    seq: u64,
    pending: Vec<String>,
    pending_bytes: usize,
    first_pending: Option<Instant>,
    err_count: u64,
    can_rotate: bool,
    tier1_closed: bool,
}

impl WriterTask {
    pub fn new(dir: PathBuf, updater_state: Option<PathBuf>, cfg: DiagnosticsConfig) -> Self {
        Self {
            dir,
            updater_state,
            cfg,
            seq: 0,
            pending: Vec::new(),
            pending_bytes: 0,
            first_pending: None,
            err_count: 0,
            can_rotate: false,
            tier1_closed: false,
        }
    }

    /// The writer loop. Drains tier-1 (lifecycle, undroppable) ahead of
    /// stderr on every wakeup, flushes on the documented triggers, and
    /// exits after a final flush once tier-1 closes and stderr is empty.
    pub async fn run(mut self, mut tier1: mpsc::UnboundedReceiver<Rec>, stderr: Arc<StderrQueue>) {
        if let Err(e) = fs::create_dir_all(&self.dir) {
            self.note_error(&format!("create {}: {e}", self.dir.display()));
            // Writer without a directory: drain forever so producers
            // never block, write nothing.
            while tier1.recv().await.is_some() {}
            return;
        }
        self.can_rotate = acquire_rotation_lock(&self.dir);
        self.import_upwatch();

        loop {
            // Flush-deadline sleep: far future when nothing is pending.
            let deadline = self
                .first_pending
                .map(|t| t + FLUSH_WAIT)
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
            let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
            tokio::pin!(sleep);

            tokio::select! {
                rec = tier1.recv() => {
                    match rec {
                        Some(rec) => self.push(rec),
                        None => {
                            self.tier1_closed = true;
                            self.drain_stderr(&stderr);
                            self.flush();
                            return;
                        }
                    }
                }
                _ = stderr.notify.notified() => {
                    self.drain_stderr(&stderr);
                }
                _ = &mut sleep => {
                    self.flush();
                }
            }

            // Drain anything immediately available before evaluating
            // flush triggers - a batch boundary should not split a
            // burst that arrived together.
            while let Ok(rec) = tier1.try_recv() {
                self.push(rec);
            }
            self.drain_stderr(&stderr);

            let threshold_hit =
                self.pending.len() >= FLUSH_RECORDS || self.pending_bytes >= FLUSH_BYTES;
            let deadline_hit = self
                .first_pending
                .is_some_and(|t| t.elapsed() >= FLUSH_WAIT);
            if threshold_hit || deadline_hit {
                self.flush();
            }
        }
    }

    fn push(&mut self, rec: Rec) {
        let line = self.serialize(rec);
        self.pending_bytes += line.len();
        self.pending.push(line);
        if self.first_pending.is_none() {
            self.first_pending = Some(Instant::now());
        }
        if self.pending.len() >= FLUSH_RECORDS || self.pending_bytes >= FLUSH_BYTES {
            self.flush();
        }
    }

    fn drain_stderr(&mut self, stderr: &Arc<StderrQueue>) {
        let (recs, dropped) = stderr.drain();
        if dropped > 0 {
            let mut fields = Map::new();
            fields.insert(
                "line".into(),
                Value::String(format!("[dropped {dropped} stderr lines]")),
            );
            fields.insert("attribution".into(), json!("unattributed"));
            fields.insert("marker".into(), json!("drop"));
            self.push(Rec {
                kind: "stderr",
                generation: None,
                source: "host",
                fields,
            });
        }
        for rec in recs {
            self.push(rec);
        }
    }

    /// Serialize with the writer-stamped envelope: v, at (host write
    /// time), seq (per writer process), source, kind, generation.
    fn serialize(&mut self, rec: Rec) -> String {
        self.seq += 1;
        let mut obj = Map::new();
        obj.insert("v".into(), json!(1));
        obj.insert("at".into(), json!(now_rfc3339()));
        obj.insert("seq".into(), json!(self.seq));
        obj.insert("source".into(), json!(rec.source));
        obj.insert("kind".into(), json!(rec.kind));
        if let Some(g) = rec.generation {
            obj.insert("generation".into(), json!(g));
        }
        for (k, v) in rec.fields {
            obj.insert(k, v);
        }
        let mut s = serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into());
        s.push('\n');
        s
    }

    /// One batch write: rotate first if the cap demands it, then
    /// open-append-close. Never held open across batches.
    fn flush(&mut self) {
        if self.pending.is_empty() {
            self.first_pending = None;
            return;
        }
        let body = self.pending.concat();
        let bytes = body.len();
        self.pending.clear();
        self.pending_bytes = 0;
        self.first_pending = None;

        self.maybe_rotate(bytes);
        let path = self.dir.join(EVENTS_FILE);
        let result = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| {
                use std::io::Write;
                f.write_all(body.as_bytes())?;
                f.flush()
            });
        if let Err(e) = result {
            self.err_count += 1;
            if self.err_count == 1 {
                self.note_error(&format!("append {}: {e}", path.display()));
            }
        }
    }

    /// Byte-cap rotation: rename events.jsonl to events.1.jsonl shifting
    /// older shards, guarded by writer.lock. On any failure (another
    /// process holds the file open on Windows, a live second instance
    /// owns rotation) skip rotation and keep appending; the next batch
    /// retries. A log slightly over cap beats a writer that blocks.
    fn maybe_rotate(&mut self, incoming: usize) {
        if !self.can_rotate {
            return;
        }
        let path = self.dir.join(EVENTS_FILE);
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if size + incoming as u64 <= self.cfg.max_bytes {
            return;
        }
        // Shift shards down: events.(n-1) -> events.n, dropping the oldest.
        let retained = self.cfg.retained_files;
        for i in (1..=retained).rev() {
            let older = self.dir.join(format!("events.{i}.jsonl"));
            let newer = self.dir.join(format!("events.{}.jsonl", i + 1));
            if i == retained && older.exists() {
                let _ = fs::remove_file(&older);
            } else if older.exists() {
                let _ = fs::rename(&older, &newer);
            }
        }
        let first = self.dir.join("events.1.jsonl");
        // Windows: another process may hold it open. Keep appending to
        // the un-rotated file; the next batch retries.
        let _ = fs::rename(&path, &first);
    }

    /// Import new upwatch.log lines into upwatch.jsonl, idempotently:
    /// the offset file remembers how far the last boot read. The log is
    /// head-truncated at its own cap, so a file SMALLER than the
    /// recorded offset means truncation happened; restart at zero and
    /// accept that reshuffled old lines may duplicate (they carry their
    /// own timestamps - a reader can dedupe, losing them is worse).
    fn import_upwatch(&mut self) {
        let Some(state) = &self.updater_state else {
            return;
        };
        let log = state.join("upwatch.log");
        let Ok(content) = fs::read_to_string(&log) else {
            return;
        };
        let offset_path = self.dir.join(IMPORT_OFFSET_FILE);
        let mut offset: u64 = fs::read_to_string(&offset_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("offset").and_then(Value::as_u64))
            .unwrap_or(0);
        if (content.len() as u64) < offset {
            offset = 0;
        }
        let mut lines_written = 0u64;
        let mut new_offset = offset;
        let mut batch = String::new();
        for line in content[offset as usize..].lines() {
            if line.trim().is_empty() {
                new_offset += 1;
                continue;
            }
            new_offset += line.len() as u64 + 1;
            self.seq += 1;
            let rec = json!({
                "v": 1,
                "at": now_rfc3339(),
                "seq": self.seq,
                "source": "upwatch",
                "kind": "upwatch",
                "line": line,
            });
            batch.push_str(&rec.to_string());
            batch.push('\n');
            lines_written += 1;
        }
        if lines_written > 0 {
            let path = self.dir.join(UPWATCH_FILE);
            let ok = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut f| {
                    use std::io::Write;
                    f.write_all(batch.as_bytes())
                });
            if ok.is_ok() {
                let _ = fs::write(&offset_path, json!({"offset": new_offset}).to_string());
            }
        }
    }

    fn note_error(&self, msg: &str) {
        eprintln!("pylair: diagnostics writer: {msg} (further write errors suppressed)");
    }
}

// ---- writer.lock ------------------------------------------------------------

/// Rotation ownership, fail-if-exists with pid-liveness takeover - the
/// same pattern as `upwatch.lock` (decision 0011). A live holder wins;
/// a stale lock is replaced. Only serializes ROTATION: ordinary appends
/// race rarely by design and a torn line is preferable to blocking.
fn acquire_rotation_lock(dir: &Path) -> bool {
    let path = dir.join(LOCK_FILE);
    let me = std::process::id();
    if let Ok(content) = fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<Value>(&content) {
            let pid = v.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
            if pid_alive(pid) {
                return false;
            }
        }
        let _ = fs::remove_file(&path);
    }
    match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
    {
        Ok(mut f) => {
            use std::io::Write;
            let body = json!({
                "pid": me,
                "at_ms": super::timefmt::now_ms(),
            });
            let _ = f.write_all(body.to_string().as_bytes());
            true
        }
        Err(_) => false,
    }
}

/// Test hook: rotate/lock internals are exercised through the writer's
/// public run(), but lock takeover needs direct access.
#[cfg(test)]
pub(crate) fn acquire_rotation_lock_for_test(dir: &Path) -> bool {
    acquire_rotation_lock(dir)
}

#[cfg(unix)]
pub(crate) fn pid_alive(pid: u32) -> bool {
    unsafe {
        libc::kill(pid as i32, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(windows)]
pub(crate) fn pid_alive(pid: u32) -> bool {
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

#[cfg(test)]
#[path = "writer_tests.rs"]
mod writer_tests;
