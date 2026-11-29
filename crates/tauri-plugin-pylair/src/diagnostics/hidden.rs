//! Hidden offline support-bundle mode (`--pylair-diagnostics`).
//!
//! This runs before GUI initialization. It reads only files already on disk,
//! writes the bundle atomically, and exits. `health` is null because there is
//! no live supervisor to snapshot.

use super::bundle::{export_bundle, BundleInput};
use super::{DiagnosticsConfig, StderrMode};
use serde_json::Value;
use std::path::PathBuf;
use tauri::utils::config::AppDirectoriesOverride;

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
}

fn data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA").map(PathBuf::from)
    }
    #[cfg(target_os = "macos")]
    {
        return home_dir().map(|h| h.join("Library/Application Support"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            let path = PathBuf::from(xdg);
            if !path.as_os_str().is_empty() {
                return Some(path);
            }
        }
        return home_dir().map(|h| h.join(".local/share"));
    }
    #[cfg(not(any(unix, windows)))]
    None
}

fn resolve_override(path: &std::path::Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("$DATA") {
        if let Some(base) = data_dir() {
            return base.join(rest.trim_start_matches(['/', '\\']));
        }
    }
    if let Some(rest) = text.strip_prefix("$HOME") {
        if let Some(base) = home_dir() {
            return base.join(rest.trim_start_matches(['/', '\\']));
        }
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        exe_dir().join(path)
    }
}

/// Resolve the app-data directory before an AppHandle exists. This mirrors
/// Tauri's documented default (`platform data dir / identifier`) and the
/// two appDirectoriesOverride shapes closely enough for hidden recovery.
pub fn app_data_dir_from_context<R: tauri::Runtime>(ctx: &tauri::Context<R>) -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        if let Some(path) = std::env::var_os("PYLAIR_APP_DATA_DIR") {
            return Some(PathBuf::from(path));
        }
    }
    let app = &ctx.config().app;
    if let Some(overrides) = &app.app_directories_override {
        match overrides {
            AppDirectoriesOverride::Root(root) => return Some(resolve_override(root)),
            AppDirectoriesOverride::Directories(dirs) => {
                if let Some(data) = &dirs.data {
                    return Some(resolve_override(data));
                }
            }
        }
    }
    data_dir().map(|base| base.join(&ctx.config().identifier))
}

fn diagnostics_config<R: tauri::Runtime>(ctx: &tauri::Context<R>) -> DiagnosticsConfig {
    ctx.config()
        .plugins
        .0
        .get("pylair")
        .and_then(|v| v.get("diagnostics"))
        .and_then(|v| serde_json::from_value::<DiagnosticsConfig>(v.clone()).ok())
        .map(|c| c.clamped().0)
        .unwrap_or_default()
}

fn stderr_storage_mode(config: &DiagnosticsConfig) -> StderrMode {
    config.stderr
}

fn resource_dir<R: tauri::Runtime>(ctx: &tauri::Context<R>) -> Option<PathBuf> {
    tauri::utils::platform::resource_dir(ctx.package_info(), &tauri::Env::default()).ok()
}

fn export_hidden_bundle<R: tauri::Runtime>(
    ctx: &tauri::Context<R>,
    app_data_override: Option<PathBuf>,
) -> std::io::Result<PathBuf> {
    let app_data = app_data_override
        .or_else(|| app_data_dir_from_context(ctx))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "app data directory unavailable",
            )
        })?;
    let conf = ctx.config();
    let input = BundleInput {
        app_name: conf
            .product_name
            .clone()
            .unwrap_or_else(|| conf.identifier.clone()),
        app_version: conf.version.clone().unwrap_or_else(|| "unknown".into()),
        app_identifier: conf.identifier.clone(),
        resource_dir: resource_dir(ctx),
        install_dir: exe_dir(),
        app_data_dir: app_data,
        stderr_mode: stderr_storage_mode(&diagnostics_config(ctx)),
        health: Value::Null,
    };
    export_bundle(&input, None)?
        .ok_or_else(|| std::io::Error::other("bundle export unexpectedly cancelled"))
}

/// Hidden entry point. Return `Some(exit_code)` when `--pylair-diagnostics`
/// handled this process, or `None` for a normal application boot.
pub fn entry<R: tauri::Runtime>(ctx: &tauri::Context<R>) -> Option<i32> {
    if !std::env::args_os().any(|a| a == std::ffi::OsStr::new(super::bundle::HIDDEN_FLAG)) {
        return None;
    }
    let result = export_hidden_bundle(ctx, None);
    match result {
        Ok(path) => {
            // A GUI-subsystem process can still write to an inherited or
            // redirected console/stdout handle. If none exists this is inert.
            println!("{}", path.display());
            Some(0)
        }
        Err(e) => {
            eprintln!("pylair: support bundle export failed: {e}");
            Some(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::export_hidden_bundle;

    #[test]
    fn hidden_export_writes_a_bundle_with_null_health() {
        let root = std::env::temp_dir().join(format!(
            "pylair-hidden-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let ctx: tauri::Context<tauri::test::MockRuntime> =
            tauri::test::mock_context(tauri::test::noop_assets());
        let path = export_hidden_bundle(&ctx, Some(root.clone())).unwrap();
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("pylair-support-"));
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["schema"], 1);
        assert!(doc["health"].is_null());
        assert!(doc["events"].is_array());
        assert_eq!(doc["os"]["os"], std::env::consts::OS);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn timestamped_name_has_the_support_bundle_shape() {
        let name = super::super::bundle::timestamped_name();
        assert!(name.starts_with("pylair-support-"));
        assert!(name.ends_with(".json"));
        assert_eq!(name.len(), "pylair-support-YYYYMMDD-HHMMSS.json".len());
    }
}
