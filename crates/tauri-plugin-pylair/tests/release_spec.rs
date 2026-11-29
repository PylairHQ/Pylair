//! The release spawn spec must make `<pkg>.<mod>` importable regardless of
//! the process cwd. Regression: PYTHONPATH pointed at resources/backend, so
//! `import backend.app` only worked when launched from the right directory.

use std::process::Command;
use tauri_plugin_pylair::release_spawn_spec;

#[test]
fn release_pythonpath_resolves_app_module_from_unrelated_cwd() {
    let res = std::env::temp_dir().join(format!("pylair-relspec-{}", std::process::id()));
    let pkg = res.join("backend");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("__init__.py"), "").unwrap();
    std::fs::write(pkg.join("app.py"), "VALUE = 7\n").unwrap();
    std::fs::create_dir_all(res.join("site-packages")).unwrap();

    let spec = release_spawn_spec(&res, "backend.app", "backend");
    let pythonpath = spec
        .env
        .iter()
        .find(|(k, _)| k == "PYTHONPATH")
        .map(|(_, v)| v.clone())
        .expect("spec sets PYTHONPATH");

    let py = if cfg!(windows) { "python" } else { "python3" };
    let elsewhere = std::env::temp_dir().join("pylair-relspec-cwd");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let out = Command::new(py)
        .current_dir(&elsewhere)
        .env("PYTHONPATH", &pythonpath)
        .env("PYTHONNOUSERSITE", "1")
        .args(["-c", "import backend.app; print(backend.app.VALUE)"])
        .output()
        .expect("python runs");
    let _ = std::fs::remove_dir_all(&res);
    assert!(
        out.status.success(),
        "import failed with PYTHONPATH={pythonpath}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "7");
}

#[test]
fn release_spec_strips_inherited_python_config() {
    // An AppImage's AppRun exports PYTHONHOME at the AppDir; inheriting it
    // broke the bundled interpreter's stdlib lookup (found by the Linux
    // acceptance run). The release spec must remove it from the child env.
    let spec = release_spawn_spec(std::path::Path::new("/r"), "backend.app", "backend");
    for k in ["PYTHONHOME", "PYTHONSTARTUP", "PYTHONEXECUTABLE"] {
        assert!(spec.env_remove.iter().any(|x| x == k), "{k} not stripped");
    }
}

#[test]
fn strip_dev_tracebacks_removes_spec_carried_value_and_inheritance() {
    use tauri_plugin_pylair::{strip_dev_tracebacks, SpawnSpec};
    let mut spec = SpawnSpec::pylair(std::path::Path::new("python").into(), "backend.app");
    // a spec carrying the var (what the debug constructors produce)
    spec.env.push(("PYLAIR_DEV_TRACEBACKS".into(), "1".into()));
    strip_dev_tracebacks(&mut spec);
    assert!(
        !spec.env.iter().any(|(k, _)| k == "PYLAIR_DEV_TRACEBACKS"),
        "spec-carried value must be stripped"
    );
    assert!(
        spec.env_remove.iter().any(|k| k == "PYLAIR_DEV_TRACEBACKS"),
        "inherited value must be env_remove'd"
    );
    // idempotent - a second pass must not duplicate the removal entry
    strip_dev_tracebacks(&mut spec);
    assert_eq!(
        spec.env_remove
            .iter()
            .filter(|k| *k == "PYLAIR_DEV_TRACEBACKS")
            .count(),
        1
    );
}

#[test]
fn release_mode_spawn_drops_inherited_dev_tracebacks() {
    // The review scenario: a release app launched from a dev shell that
    // already exports PYLAIR_DEV_TRACEBACKS. env_remove semantics applied
    // to a real child - the var must not reach the runtime's os.environ,
    // which is also what isolated/warm workers inherit.
    use tauri_plugin_pylair::{release_spawn_spec, strip_dev_tracebacks};
    let res = std::env::temp_dir().join(format!("pylair-devtb-{}", std::process::id()));
    std::fs::create_dir_all(res.join("backend")).unwrap();
    std::fs::create_dir_all(res.join("site-packages")).unwrap();
    let mut spec = release_spawn_spec(&res, "backend.app", "backend");
    strip_dev_tracebacks(&mut spec);

    let py = if cfg!(windows) { "python" } else { "python3" };
    let mut cmd = Command::new(py);
    cmd.env("PYLAIR_DEV_TRACEBACKS", "1") // the dev shell the app was launched from
        .args([
            "-c",
            "import os; print(os.environ.get('PYLAIR_DEV_TRACEBACKS'))",
        ]);
    for k in &spec.env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("python runs");
    let _ = std::fs::remove_dir_all(&res);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "None",
        "the child must not inherit PYLAIR_DEV_TRACEBACKS"
    );
}

#[test]
fn strip_dev_runtime_status_removes_spec_carried_value_and_inheritance() {
    use tauri_plugin_pylair::{strip_dev_runtime_status, SpawnSpec};
    let mut spec = SpawnSpec::pylair(std::path::Path::new("python").into(), "backend.app");
    spec.env.push(("PYLAIR_RUNTIME_STATUS".into(), "x".into()));
    strip_dev_runtime_status(&mut spec);
    assert!(
        !spec.env.iter().any(|(k, _)| k == "PYLAIR_RUNTIME_STATUS"),
        "spec-carried value must be stripped"
    );
    assert!(
        spec.env_remove.iter().any(|k| k == "PYLAIR_RUNTIME_STATUS"),
        "inherited value must be env_remove'd"
    );
    strip_dev_runtime_status(&mut spec);
    assert_eq!(
        spec.env_remove
            .iter()
            .filter(|k| *k == "PYLAIR_RUNTIME_STATUS")
            .count(),
        1
    );
}

/// Release diagnostics (decision 0015 section 5): on by default with no
/// configuration, writing under `<app_data_dir>/diagnostics`. The spec
/// relevant invariant here is that nothing in the release path disables
/// them - the default config is active and the writer produces files
/// for a bare app-data-style directory.
#[test]
fn diagnostics_default_on_and_write_under_app_data() {
    use tauri_plugin_pylair::diagnostics::{diagnostics_dir, DiagnosticsConfig};
    let cfg = DiagnosticsConfig::default();
    assert!(cfg.enabled, "diagnostics are on by default");
    let app_data = std::env::temp_dir().join(format!("pylair-relspec-diag-{}", std::process::id()));
    let dir = diagnostics_dir(&app_data);
    assert_eq!(dir, app_data.join("diagnostics"));
    let (diag, fut) = tauri_plugin_pylair::diagnostics::start(dir.clone(), None, cfg);
    assert!(diag.is_active(), "default-config writer is live");
    diag.event("state", None, serde_json::Map::new());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let w = tokio::spawn(fut);
        drop(diag);
        w.await.unwrap();
    });
    let recs = tauri_plugin_pylair::diagnostics::reader::read_jsonl_file(&dir.join("events.jsonl"));
    assert_eq!(
        recs.len(),
        1,
        "record landed in the app-data diagnostics dir"
    );
    let _ = std::fs::remove_dir_all(&app_data);
}
