//! App wiring plus a torch-specific headless bridge probe.
//!
//! `--self-test` uses the plugin's standard hello probe.
//! `--self-test-embed` waits for the pinned model snapshot, calls
//! `embedding_similarity` through the real supervisor and bridge, prints the
//! JSON result, and exits.

use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tauri_plugin_pylair::{
    app_spawn_spec, eventbus, release_spawn_spec, self_test_headless, self_test_requested,
    spawn_supervisor, RuntimeEvent, SpawnSpec, State, SupervisorConfig,
};

const APP_MODULE: &str = "backend.app";
const SOURCE_DIR: &str = "backend";

// A GUI-subsystem exe has no console of its own; `println!`/`eprintln!`
// go nowhere on Windows unless we steal the parent's console first, which
// is what the plugin's self-test does. Harmless no-op without a console.
#[cfg(windows)]
fn attach_parent_console() {
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(
            windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
        );
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

fn embed_self_test_requested() -> bool {
    std::env::args().any(|a| a == "--self-test-embed")
        || std::env::var("PYLAIR_T0_EMBED_SELFTEST").is_ok()
}

fn resources_near_exe(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let stem = exe.file_stem()?.to_string_lossy();
    [
        dir.join("..").join("lib").join(stem.as_ref()),
        dir.join("..").join("Resources"),
        dir.to_path_buf(),
    ]
    .into_iter()
    .find(|p| p.join("python").exists())
    .and_then(|p| p.canonicalize().ok())
}

fn resources_from_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    resources_near_exe(&exe)
}

async fn embed_self_test_call(mut spec: SpawnSpec) -> i32 {
    if std::env::var_os("PYLAIR_APP_DATA_DIR").is_none() {
        let dir = std::env::temp_dir().join("t0-torch-app-data");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("self-test(embed): cannot create {}: {e}", dir.display());
            return 2;
        }
        spec.env.push((
            "PYLAIR_APP_DATA_DIR".into(),
            dir.to_string_lossy().into_owned(),
        ));
    }

    eprintln!(
        "self-test(embed): interpreter {}",
        spec.program.display()
    );
    let (tx, mut rx) = eventbus::pair(256);
    let (h, actor) = spawn_supervisor(spec, SupervisorConfig::default(), tx);
    tokio::spawn(actor);
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                RuntimeEvent::Stderr(line) => eprintln!("[runtime stderr] {line}"),
                RuntimeEvent::StateChanged { from, to, detail } => {
                    eprintln!("[runtime state] {from:?} -> {to:?}: {detail}")
                }
                RuntimeEvent::Exposes(_) => {}
                RuntimeEvent::HealthChanged(_) => {}
                RuntimeEvent::AppChanged(_) => {}
            }
        }
    });

    let mut states = h.subscribe_state();
    let ready = tokio::time::timeout(Duration::from_secs(120), async {
        while *states.borrow() != State::Ready {
            if states.changed().await.is_err() {
                break;
            }
        }
        *states.borrow() == State::Ready
    })
    .await;
    if !matches!(ready, Ok(true)) {
        eprintln!(
            "self-test(embed): runtime never reached Ready (state: {:?})",
            h.state()
        );
        return 4;
    }

    let result = tokio::time::timeout(
        Duration::from_secs(600),
        h.call("embedding_similarity", json!({}), None, Some(false)),
    )
    .await;
    let code = match result {
        Ok(Ok(value)) => {
            println!("self-test(embed) ok: {value}");
            0
        }
        Ok(Err(e)) => {
            eprintln!("self-test(embed): call failed: {e:?}");
            3
        }
        Err(_) => {
            eprintln!("self-test(embed): timed out waiting for model or embedding");
            5
        }
    };
    h.shutdown().await;
    code
}

fn embed_self_test_headless() -> i32 {
    attach_parent_console();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("self-test(embed): cannot build tokio runtime: {e}");
            return 2;
        }
    };
    rt.block_on(async {
        match resources_from_exe() {
            Some(res) => {
                embed_self_test_call(release_spawn_spec(&res, APP_MODULE, SOURCE_DIR)).await
            }
            None => {
                eprintln!("self-test(embed): no bundled resources near the executable");
                2
            }
        }
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Some(code) =
        tauri_plugin_pylair::diagnostics_entry::<tauri::Wry>(&tauri::generate_context!())
    {
        std::process::exit(code);
    }
    if self_test_requested() {
        std::process::exit(self_test_headless(APP_MODULE, SOURCE_DIR));
    }
    if embed_self_test_requested() {
        std::process::exit(embed_self_test_headless());
    }
    tauri::Builder::default()
        .plugin(
            tauri_plugin_pylair::Builder::new_with(|app| {
                app_spawn_spec(app, APP_MODULE, SOURCE_DIR)
            })
            .build(),
        )
        .run(tauri::generate_context!())
        .expect("error while running application");
}
