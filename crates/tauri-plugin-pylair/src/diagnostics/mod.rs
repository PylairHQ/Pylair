//! Release diagnostics (docs/decisions/0015): a bounded, privacy-
//! conservative JSONL log that exists in shipped apps. This module is
//! the storage and host-events half (PR 1); attribution, the support
//! bundle and the CLI reader are later PRs.

pub mod reader;
pub mod redact;
pub mod timefmt;
pub mod writer;

pub(crate) mod config;
mod intake;

pub use config::{DiagnosticsConfig, StderrMode};
pub(crate) use intake::set_note_diag;
#[doc(hidden)]
pub use intake::set_note_diag_for_test;
pub use intake::{diag_note, update_event, update_kv, Diag, Rec, StderrQueue};

use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;

use writer::WriterTask;

/// Start the diagnostics writer for one app instance. Returns the
/// producer handle (cloned into the supervisor, the update gate and
/// the eprintln routing) plus the writer future the caller spawns on
/// the Tauri runtime. When `enabled` is false or the directory cannot
/// be created the handle is the no-op form and the future exits
/// immediately - diagnostics must never fail the app.
///
/// `updater_state` is `<app_data_dir>/updater-state` when the updater
/// layout exists; the writer imports new upwatch.log lines from it at
/// startup, idempotently.
pub fn start(
    dir: PathBuf,
    updater_state: Option<PathBuf>,
    cfg: DiagnosticsConfig,
) -> (
    Diag,
    std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
) {
    if !cfg.enabled {
        return (Diag::disabled(), Box::pin(async {}));
    }
    let stderr = Arc::new(StderrQueue::new_pub());
    let (tx, rx) = mpsc::unbounded_channel();
    let diag = Diag::active(tx, stderr.clone(), cfg.stderr);
    let task = WriterTask::new(dir, updater_state, cfg);
    let fut = async move {
        task.run(rx, stderr).await;
    };
    (diag, Box::pin(fut))
}

/// The diagnostics directory for an app data dir, created lazily by
/// the writer itself.
pub fn diagnostics_dir(app_data: &Path) -> PathBuf {
    app_data.join("diagnostics")
}
