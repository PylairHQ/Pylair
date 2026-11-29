//! Writer integration-ish unit tests: batching, rotation, the two-tier
//! guarantee, lock takeover, racing writers and the upwatch import.
//! These drive the real writer task against temp dirs.

#[cfg(test)]
mod tests {
    use crate::diagnostics::config::MAX_BYTES_MIN;
    use crate::diagnostics::intake::{StderrQueue, STDERR_QUEUE_CAP};
    use crate::diagnostics::reader::read_jsonl_file;
    use crate::diagnostics::writer::{
        acquire_rotation_lock_for_test, WriterTask, EVENTS_FILE, LOCK_FILE, UPWATCH_FILE,
    };
    use crate::diagnostics::{Diag, DiagnosticsConfig, StderrMode};
    use serde_json::{json, Map, Value};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::mpsc;

    fn cfg() -> DiagnosticsConfig {
        DiagnosticsConfig::default()
    }

    fn tempdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pylair-diag-test-{}-{}-{}",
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

    async fn run_writer(
        dir: PathBuf,
        cfg: DiagnosticsConfig,
    ) -> (Diag, tokio::task::JoinHandle<()>) {
        let stderr = Arc::new(StderrQueue::new_pub());
        let (tx, rx) = mpsc::unbounded_channel();
        let diag = Diag::active(tx, stderr.clone(), cfg.stderr);
        let task = WriterTask::new(dir, None, cfg);
        let h = tokio::spawn(async move { task.run(rx, stderr).await });
        (diag, h)
    }

    #[tokio::test]
    async fn schema_envelope_fields_present() {
        let dir = tempdir("schema");
        let (diag, h) = run_writer(dir.clone(), cfg()).await;
        diag.event("state", Some(3), Map::new());
        drop(diag);
        h.await.unwrap();
        let recs = read_jsonl_file(&dir.join(EVENTS_FILE));
        assert_eq!(recs.len(), 1);
        let r = &recs[0];
        assert_eq!(r["v"], json!(1));
        assert!(r["at"].as_str().unwrap().ends_with('Z'));
        assert_eq!(r["seq"], json!(1));
        assert_eq!(r["source"], json!("host"));
        assert_eq!(r["kind"], json!("state"));
        assert_eq!(r["generation"], json!(3));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn flush_at_record_threshold() {
        let dir = tempdir("thresh");
        let stderr = Arc::new(StderrQueue::new_pub());
        let (tx, rx) = mpsc::unbounded_channel();
        let diag = Diag::active(tx, stderr.clone(), StderrMode::Off);
        let task = WriterTask::new(dir.clone(), None, cfg());
        let h = tokio::spawn(async move { task.run(rx, stderr).await });
        for _ in 0..super::super::FLUSH_RECORDS {
            diag.event("state", None, Map::new());
        }
        let path = dir.join(EVENTS_FILE);
        for _ in 0..200 {
            if path.exists() && fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(path.exists(), "flush at record cap wrote the file");
        drop(diag);
        h.await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rotation_renames_shard_at_cap() {
        let dir = tempdir("rotate");
        let mut c = cfg();
        c.max_bytes = MAX_BYTES_MIN;
        let stderr = Arc::new(StderrQueue::new_pub());
        let (tx, rx) = mpsc::unbounded_channel();
        let diag = Diag::active(tx, stderr.clone(), StderrMode::Off);
        let task = WriterTask::new(dir.clone(), None, c);
        let h = tokio::spawn(async move { task.run(rx, stderr).await });
        let fat = "x".repeat(1024);
        // 300 records flush as 256 + 44: the second flush evaluates
        // rotation against the 256 KiB already on disk and renames.
        for _ in 0..300 {
            let mut f = Map::new();
            f.insert("pad".into(), Value::String(fat.clone()));
            diag.event("state", None, f);
        }
        drop(diag);
        h.await.unwrap();
        assert!(
            dir.join("events.1.jsonl").exists(),
            "rotation produced events.1.jsonl"
        );
        let total = read_jsonl_file(&dir.join(EVENTS_FILE)).len()
            + read_jsonl_file(&dir.join("events.1.jsonl")).len();
        assert_eq!(total, 300, "rotation shifts shards, never drops records");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stderr_flood_never_evicts_lifecycle() {
        let dir = tempdir("twotier");
        let stderr = Arc::new(StderrQueue::new_pub());
        let (tx, rx) = mpsc::unbounded_channel();
        let diag = Diag::active(tx, stderr.clone(), StderrMode::Full);
        let task = WriterTask::new(dir.clone(), None, cfg());
        let h = tokio::spawn(async move { task.run(rx, stderr).await });
        diag.event("lifecycle-before", Some(1), Map::new());
        for i in 0..5000 {
            diag.stderr_line(Some(1), &format!("flood line {i}"));
        }
        diag.event("lifecycle-after", Some(1), Map::new());
        drop(diag);
        h.await.unwrap();
        let recs = read_jsonl_file(&dir.join(EVENTS_FILE));
        let kinds: Vec<&str> = recs.iter().filter_map(|r| r["kind"].as_str()).collect();
        assert!(
            kinds.contains(&"lifecycle-before"),
            "tier-1 before flood survived"
        );
        assert!(
            kinds.contains(&"lifecycle-after"),
            "tier-1 after flood survived"
        );
        let plain = recs
            .iter()
            .filter(|r| r["kind"] == "stderr" && r["marker"].is_null())
            .count();
        assert!(
            plain <= STDERR_QUEUE_CAP + 512,
            "stderr volume bounded, got {plain}"
        );
        assert!(
            recs.iter().any(|r| r["line"]
                .as_str()
                .is_some_and(|l| l.starts_with("[dropped "))),
            "drop marker present"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_lock_takeover_and_live_holder() {
        let dir = tempdir("lock");
        // A lock naming a dead pid is stale: takeover succeeds.
        let dead = json!({"pid": 4_000_000_000u32, "at_ms": 0});
        fs::write(dir.join(LOCK_FILE), dead.to_string()).unwrap();
        assert!(acquire_rotation_lock_for_test(&dir), "stale lock replaced");
        // Now this process holds it: a second acquirer sees a live pid.
        assert!(!acquire_rotation_lock_for_test(&dir), "live holder wins");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn two_writers_same_directory_no_panic() {
        let dir = tempdir("racing");
        let (d1, h1) = run_writer(dir.clone(), cfg()).await;
        let (d2, h2) = run_writer(dir.clone(), cfg()).await;
        for i in 0..50u64 {
            let mut f = Map::new();
            f.insert("writer".into(), json!(1));
            d1.event("state", Some(i), f.clone());
            f.insert("writer".into(), json!(2));
            d2.event("state", Some(i), f);
        }
        drop(d1);
        drop(d2);
        h1.await.unwrap();
        h2.await.unwrap();
        let mut total = read_jsonl_file(&dir.join(EVENTS_FILE)).len();
        for shard in ["events.1.jsonl", "events.2.jsonl"] {
            total += read_jsonl_file(&dir.join(shard)).len();
        }
        assert!(total >= 90, "nearly all records landed, got {total}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stderr_off_records_nothing() {
        let dir = tempdir("off");
        let stderr = Arc::new(StderrQueue::new_pub());
        let (tx, rx) = mpsc::unbounded_channel();
        let mut c = cfg();
        c.stderr = StderrMode::Off;
        let diag = Diag::active(tx, stderr.clone(), StderrMode::Off);
        let task = WriterTask::new(dir.clone(), None, c);
        let h = tokio::spawn(async move { task.run(rx, stderr).await });
        diag.stderr_line(Some(1), "secret line");
        diag.event("state", None, Map::new());
        drop(diag);
        h.await.unwrap();
        let recs = read_jsonl_file(&dir.join(EVENTS_FILE));
        assert!(recs.iter().all(|r| r["kind"] != "stderr"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stderr_redacted_mode_redacts_lines() {
        let dir = tempdir("redact");
        let stderr = Arc::new(StderrQueue::new_pub());
        let (tx, rx) = mpsc::unbounded_channel();
        let diag = Diag::active(tx, stderr.clone(), StderrMode::Redacted);
        let task = WriterTask::new(dir.clone(), None, cfg());
        let h = tokio::spawn(async move { task.run(rx, stderr).await });
        diag.stderr_line(
            Some(1),
            "Authorization: Bearer abcdef0123456789abcdef0123456789abcdef01",
        );
        drop(diag);
        h.await.unwrap();
        let recs = read_jsonl_file(&dir.join(EVENTS_FILE));
        let line = recs[0]["line"].as_str().unwrap();
        assert!(!line.contains("abcdef0123456789"), "token redacted: {line}");
        assert!(line.contains("<redacted>"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upwatch_import_is_idempotent() {
        let dir = tempdir("upwatch");
        let state = tempdir("upwatch-state");
        fs::write(
            state.join("upwatch.log"),
            "[wd 100] first line\n[wd 200] second line\n",
        )
        .unwrap();
        let mut task = WriterTask::new(dir.clone(), Some(state.clone()), cfg());
        task.import_upwatch();
        let mut task = WriterTask::new(dir.clone(), Some(state.clone()), cfg());
        task.import_upwatch();
        let recs = read_jsonl_file(&dir.join(UPWATCH_FILE));
        assert_eq!(recs.len(), 2, "no duplicate import across boots");
        assert!(recs.iter().all(|r| r["source"] == "upwatch"));
        fs::write(
            state.join("upwatch.log"),
            "[wd 100] first line\n[wd 200] second line\n[wd 300] third line\n",
        )
        .unwrap();
        let mut task = WriterTask::new(dir.clone(), Some(state.clone()), cfg());
        task.import_upwatch();
        assert_eq!(read_jsonl_file(&dir.join(UPWATCH_FILE)).len(), 3);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&state);
    }
}
