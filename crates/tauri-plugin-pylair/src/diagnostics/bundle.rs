//! Support-bundle collection and export (decision 0015 section 4).
//!
//! A bundle is one JSON document written locally. Collection never uses the
//! network. Export redaction runs even when the storage-time stderr mode was
//! `full`: the manifest records the storage mode, not a license to export
//! credential-shaped text.

use super::{read_jsonl_lossy, redact, StderrMode, EVENTS_FILE, UPWATCH_FILE};
use regex::Regex;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const BUNDLE_SCHEMA: u32 = 1;
pub const COMPAT_FILE: &str = "pylair-compat.json";
pub const HIDDEN_FLAG: &str = "--pylair-diagnostics";

fn unix_parts() -> (u64, u64, u64, u64, u64, u64) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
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
    (
        year as u64,
        month as u64,
        day as u64,
        rem / 3600,
        (rem / 60) % 60,
        rem % 60,
    )
}

pub fn timestamped_name() -> String {
    let (y, mo, d, h, mi, s) = unix_parts();
    format!("pylair-support-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}.json")
}

pub(crate) fn rfc3339_now() -> String {
    let (y, mo, d, h, mi, s) = unix_parts();
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

fn normalize_path(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn slash_variants(path: &Path) -> Vec<String> {
    let original = path.to_string_lossy().into_owned();
    let canonical = normalize_path(path).to_string_lossy().into_owned();
    let mut bases = vec![original];
    if !bases.contains(&canonical) {
        bases.push(canonical);
    }
    let mut out = Vec::new();
    for base in bases {
        for variant in [
            base.clone(),
            base.replace('\\', "/"),
            base.replace('/', "\\"),
        ] {
            if !out.contains(&variant) {
                out.push(variant);
            }
        }
    }
    out.sort_by_key(String::len);
    out.reverse();
    out
}

fn boundary_ok(next: Option<char>) -> bool {
    match next {
        None => true,
        // A path in prose or a traceback is normally followed by punctuation,
        // whitespace, a quote, a closing bracket, or a path separator. Another
        // identifier character means this was only a string-prefix collision.
        Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => false,
        _ => true,
    }
}

fn replace_path_prefix(input: &str, prefix: &str, placeholder: &str) -> String {
    if prefix.is_empty() {
        return input.to_string();
    }
    let insensitive = cfg!(windows);
    let haystack = if insensitive {
        input.to_lowercase()
    } else {
        input.to_string()
    };
    let needle = if insensitive {
        prefix.to_lowercase()
    } else {
        prefix.to_string()
    };
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while let Some(rel) = haystack[pos..].find(&needle) {
        let at = pos + rel;
        let end = at + prefix.len();
        let next = input[end..].chars().next();
        if boundary_ok(next) {
            out.push_str(&input[pos..at]);
            out.push_str(placeholder);
            pos = end;
        } else {
            out.push_str(&input[pos..end]);
            pos = end;
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn normalize_paths(input: &str, install_dir: &Path, app_data_dir: &Path) -> String {
    let mut s = input.to_string();
    // App data can live under the install tree only in unusual portable
    // layouts; normalize the longer concrete prefixes first either way.
    let mut paths = vec![
        (install_dir.to_path_buf(), "<install>"),
        (app_data_dir.to_path_buf(), "<app-data>"),
    ];
    paths.sort_by_key(|(p, _)| p.as_os_str().len());
    paths.reverse();
    for (path, placeholder) in paths {
        for variant in slash_variants(&path) {
            s = replace_path_prefix(&s, &variant, placeholder);
        }
    }
    s
}

fn hostname_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"([A-Za-z][A-Za-z0-9+.-]*://)([^\s/@]+@)?([A-Za-z0-9.-]+)(:[0-9]+)?")
            .expect("export hostname regex compiles")
    })
}

fn is_loopback(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    h == "localhost" || h == "::1" || h.starts_with("127.")
}

/// Reduce URL hostnames to the host OS type. Loopback stays readable because
/// the wrap URL is explicitly allowed to be recorded and identifies no user or
/// network location.
pub fn redact_hostnames(input: &str) -> String {
    let os = std::env::consts::OS;
    hostname_re()
        .replace_all(input, |caps: &regex::Captures<'_>| {
            let host = &caps[3];
            let replacement = if is_loopback(host) {
                host.to_string()
            } else {
                format!("<host:{os}>")
            };
            format!(
                "{}{}{}{}",
                &caps[1],
                caps.get(2).map(|m| m.as_str()).unwrap_or(""),
                replacement,
                caps.get(4).map(|m| m.as_str()).unwrap_or("")
            )
        })
        .into_owned()
}

pub fn export_redact_string(input: &str, install_dir: &Path, app_data_dir: &Path) -> String {
    let normalized = normalize_paths(input, install_dir, app_data_dir);
    redact_hostnames(&redact::redact(&normalized))
}

fn redact_value(value: &mut Value, install_dir: &Path, app_data_dir: &Path) {
    match value {
        Value::String(s) => *s = export_redact_string(s, install_dir, app_data_dir),
        Value::Array(items) => {
            for item in items {
                redact_value(item, install_dir, app_data_dir);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                redact_value(item, install_dir, app_data_dir);
            }
        }
        _ => {}
    }
}

fn rotated_event_shards(diag_dir: &Path) -> Vec<PathBuf> {
    let mut shards = Vec::new();
    if let Ok(entries) = fs::read_dir(diag_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(rest) = name.strip_prefix("events.") else {
                continue;
            };
            let Some(n) = rest
                .strip_suffix(".jsonl")
                .and_then(|n| n.parse::<u64>().ok())
            else {
                continue;
            };
            shards.push((n, entry.path()));
        }
    }
    // Higher numbers are older. Read them first so the export is in the
    // closest available approximation of chronological order.
    shards.sort_by_key(|(n, _)| *n);
    shards.reverse();
    shards.into_iter().map(|(_, p)| p).collect()
}

fn append_events(events: &mut Vec<Value>, path: &Path, shard: &str) {
    for mut event in read_jsonl_lossy(path) {
        if let Value::Object(map) = &mut event {
            map.entry("shard".to_string())
                .or_insert_with(|| json!(shard));
        }
        events.push(event);
    }
}

fn append_unimported_upwatch(events: &mut Vec<Value>, diag_dir: &Path) {
    let app_data = diag_dir.parent().unwrap_or(diag_dir);
    let source = app_data
        .join(crate::update::STATE_SUBDIR)
        .join("upwatch.log");
    let Ok(bytes) = fs::read(&source) else {
        return;
    };
    let mut offset = fs::read_to_string(diag_dir.join(super::UPWATCH_OFFSET_FILE))
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    if offset > bytes.len() {
        offset = 0;
    }
    let tail = &bytes[offset..];
    let Some(complete) = tail.iter().rposition(|b| *b == b'\n').map(|p| p + 1) else {
        return;
    };
    for raw in tail[..complete].split(|b| *b == b'\n') {
        if raw.is_empty() {
            continue;
        }
        events.push(json!({
            "v": 1,
            "at": rfc3339_now(),
            "source": "upwatch",
            "kind": "upwatch",
            "seq": 0,
            "line": String::from_utf8_lossy(raw),
            "shard": "upwatch.log",
        }));
    }
}

/// Read the current, rotated and watchdog shards. Torn lines and malformed
/// rows are skipped by the shared lossy JSONL reader.
pub fn collect_events(diag_dir: &Path) -> Vec<Value> {
    let mut events = Vec::new();
    for path in rotated_event_shards(diag_dir) {
        let shard = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "rotated".into());
        append_events(&mut events, &path, &shard);
    }
    append_events(&mut events, &diag_dir.join(EVENTS_FILE), EVENTS_FILE);
    append_events(&mut events, &diag_dir.join(UPWATCH_FILE), UPWATCH_FILE);
    append_unimported_upwatch(&mut events, diag_dir);
    events
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatTuple {
    pub npm: Option<String>,
    pub krate: Option<String>,
    pub python: Option<String>,
}

impl Default for CompatTuple {
    fn default() -> Self {
        Self {
            npm: None,
            krate: Some(env!("CARGO_PKG_VERSION").to_string()),
            python: None,
        }
    }
}

impl CompatTuple {
    pub fn as_json(&self) -> Value {
        json!({
            "npm": self.npm,
            "crate": self.krate,
            "python": self.python,
        })
    }
}

/// Read the compatibility tuple the build staged as a resource. The crate
/// version is always the version this plugin binary was compiled from; npm
/// and Python are null when no build metadata resource exists (notably a
/// bare dev run).
pub fn compat_tuple(resource_dir: Option<&Path>) -> CompatTuple {
    let mut out = CompatTuple::default();
    if let Some(dir) = resource_dir {
        if let Ok(text) = fs::read_to_string(dir.join(COMPAT_FILE)) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                out.npm = v
                    .get("npm")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or(out.npm);
                out.krate = v
                    .get("crate")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or(out.krate);
                out.python = v
                    .get("python")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or(out.python);
            }
        }
    }
    out
}

#[cfg(windows)]
pub fn os_version() -> String {
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
    unsafe {
        let mut v: OSVERSIONINFOW = std::mem::zeroed();
        v.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
        if RtlGetVersion(&mut v) == 0 {
            return format!(
                "{}.{}.{}",
                v.dwMajorVersion, v.dwMinorVersion, v.dwBuildNumber
            );
        }
    }
    "unknown".into()
}

#[cfg(unix)]
pub fn os_version() -> String {
    unsafe {
        let mut uts: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut uts) == 0 {
            let release = std::ffi::CStr::from_ptr(uts.release.as_ptr())
                .to_string_lossy()
                .into_owned();
            if !release.is_empty() {
                return release;
            }
        }
    }
    "unknown".into()
}

#[cfg(not(any(unix, windows)))]
pub fn os_version() -> String {
    "unknown".into()
}

pub struct BundleInput {
    pub app_name: String,
    pub app_version: String,
    pub app_identifier: String,
    pub resource_dir: Option<PathBuf>,
    pub install_dir: PathBuf,
    pub app_data_dir: PathBuf,
    pub stderr_mode: StderrMode,
    pub health: Value,
}

fn stderr_mode_name(mode: StderrMode) -> &'static str {
    match mode {
        StderrMode::Redacted => "redacted",
        StderrMode::Off => "off",
        StderrMode::Full => "full",
    }
}

/// Build the redacted support-bundle document. Pure except for reading the
/// shards, so tests can round-trip it without a Tauri runtime.
pub fn build_document(input: &BundleInput) -> Value {
    let diag_dir = input.app_data_dir.join("diagnostics");
    let mut health = input.health.clone();
    let mut events = collect_events(&diag_dir);
    redact_value(&mut health, &input.install_dir, &input.app_data_dir);
    for event in &mut events {
        redact_value(event, &input.install_dir, &input.app_data_dir);
    }
    json!({
        "schema": BUNDLE_SCHEMA,
        "created_at": rfc3339_now(),
        "app": {
            "name": input.app_name,
            "version": input.app_version,
            "identifier": input.app_identifier,
        },
        "pylair": compat_tuple(input.resource_dir.as_deref()).as_json(),
        "os": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "version": os_version(),
        },
        "health": health,
        "events": events,
        "redaction": {
            "stderr": stderr_mode_name(input.stderr_mode),
            "rules": redact::REDACTOR_VERSION,
        }
    })
}

#[cfg(windows)]
fn rename_replace(temp: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let wide = |p: &Path| -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let temp_w = wide(temp);
    let path_w = wide(path);
    let ok = unsafe {
        MoveFileExW(
            temp_w.as_ptr(),
            path_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn rename_replace(temp: &Path, path: &Path) -> io::Result<()> {
    fs::rename(temp, path)
}

/// Write bytes atomically in the destination directory: complete temp file,
/// flush, then rename over the destination. No temporary sibling is left
/// behind on success.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bundle path has no parent"))?;
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bundle path has no file name"))?
        .to_string_lossy();
    let mut temp = None;
    for attempt in 0..100u32 {
        let candidate = parent.join(format!(".{name}.tmp-{}-{attempt}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut f) => {
                let result = f
                    .write_all(bytes)
                    .and_then(|()| f.flush())
                    .and_then(|()| f.sync_all());
                drop(f);
                if let Err(e) = result {
                    let _ = fs::remove_file(&candidate);
                    return Err(e);
                }
                temp = Some(candidate);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let temp = temp.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate bundle temp file",
        )
    })?;
    match rename_replace(&temp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&temp);
            Err(e)
        }
    }
}

pub type SaveAsChooser = dyn Fn(Option<PathBuf>, String) -> Option<PathBuf> + Send + Sync;

/// The production native Save As dialog, shared with wrap downloads through
/// the existing rfd dependency.
pub fn rfd_save_as(download_dir: Option<PathBuf>, file_name: String) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new()
        .set_title("Create support bundle")
        .set_file_name(&file_name);
    if let Some(dir) = download_dir {
        dialog = dialog.set_directory(dir);
    }
    dialog.save_file()
}

/// Collect and write a bundle. When `save_as` is present the chooser decides
/// the destination; `None` from the chooser is a user cancel and returns
/// `Ok(None)`. Otherwise the timestamped file goes beside the log shards.
pub fn export_bundle(
    input: &BundleInput,
    save_as: Option<&SaveAsChooser>,
) -> io::Result<Option<PathBuf>> {
    let file_name = timestamped_name();
    let destination = match save_as {
        Some(choose) => choose(None, file_name),
        None => Some(input.app_data_dir.join("diagnostics").join(file_name)),
    };
    let Some(destination) = destination else {
        return Ok(None);
    };
    let document = build_document(input);
    let bytes = serde_json::to_vec_pretty(&document).map_err(io::Error::other)?;
    let mut bytes = bytes;
    bytes.push(b'\n');
    write_atomic(&destination, &bytes)?;
    Ok(Some(destination))
}

#[cfg(any(windows, test))]
pub fn windows_select_arg(path: &Path) -> String {
    // Explorer parses /select itself rather than honouring argv boundaries.
    // The embedded quotes keep spaces and commas inside one file argument.
    format!("/select,\"{}\"", path.display())
}

fn spawn_and_reap(cmd: &mut std::process::Command) -> io::Result<()> {
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Open the OS file manager with the bundle selected (or its parent on
/// Linux, where xdg-open has no portable select operation). No network and
/// no new dependency: these are the platform shell commands.
pub fn reveal_in_file_manager(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let arg = windows_select_arg(path);
        spawn_and_reap(std::process::Command::new("explorer.exe").arg(arg))
            .map_err(io::Error::other)
    }
    #[cfg(target_os = "macos")]
    {
        spawn_and_reap(std::process::Command::new("open").arg("-R").arg(path))
            .map_err(io::Error::other)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = path.parent().unwrap_or(path);
        spawn_and_reap(std::process::Command::new("xdg-open").arg(dir)).map_err(io::Error::other)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported platform",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pylair-bundle-test-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn input(root: &Path) -> BundleInput {
        BundleInput {
            app_name: "Example".into(),
            app_version: "1.2.3".into(),
            app_identifier: "com.example.app".into(),
            resource_dir: None,
            install_dir: root.join("install"),
            app_data_dir: root.to_path_buf(),
            stderr_mode: StderrMode::Redacted,
            health: json!({"version": 1}),
        }
    }

    #[test]
    fn windows_select_argument_quotes_commas_and_spaces() {
        let path = Path::new(r"C:\Users\Example\bundle, with spaces.json");
        assert_eq!(
            windows_select_arg(path),
            r#"/select,"C:\Users\Example\bundle, with spaces.json""#
        );
    }

    #[test]
    fn schema_round_trip() {
        let root = tmp("schema");
        let doc = build_document(&input(&root));
        assert_eq!(doc["schema"], 1);
        assert_eq!(doc["app"]["name"], "Example");
        assert_eq!(doc["app"]["version"], "1.2.3");
        assert_eq!(doc["app"]["identifier"], "com.example.app");
        assert_eq!(doc["pylair"]["crate"], env!("CARGO_PKG_VERSION"));
        assert_eq!(doc["os"]["os"], std::env::consts::OS);
        assert_eq!(doc["os"]["arch"], std::env::consts::ARCH);
        assert_eq!(doc["health"]["version"], 1);
        assert!(doc["events"].is_array());
        assert_eq!(doc["redaction"]["stderr"], "redacted");
        let text = serde_json::to_string(&doc).unwrap();
        let round: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(round, doc);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn export_redaction_removes_tokens_home_and_host_and_normalizes_paths() {
        let root = tmp("redaction");
        let install = root.join("install");
        let secret = "sk-proj-Abcd1234efgh5678ijkl9012";
        let input = format!(
            "password=hunter2 token {secret} home {} url https://example.com/a?q=1 install {}",
            root.display(),
            install.display()
        );
        let out = export_redact_string(&input, &install, &root);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(!out.contains(secret), "{out}");
        assert!(!out.contains(&root.display().to_string()), "{out}");
        assert!(out.contains("<app-data>"), "{out}");
        assert!(out.contains("<install>"), "{out}");
        assert!(!out.contains("example.com"), "{out}");
        assert!(
            out.contains(&format!("<host:{}>", std::env::consts::OS)),
            "{out}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rotated_and_current_shards_export_oldest_first() {
        let root = tmp("shards");
        let diag = root.join("diagnostics");
        fs::create_dir_all(&diag).unwrap();
        fs::write(
            diag.join("events.2.jsonl"),
            "{\"v\":1,\"kind\":\"oldest\"}\n",
        )
        .unwrap();
        fs::write(
            diag.join("events.1.jsonl"),
            "{\"v\":1,\"kind\":\"older\"}\n",
        )
        .unwrap();
        fs::write(diag.join(EVENTS_FILE), "{\"v\":1,\"kind\":\"current\"}\n").unwrap();
        let events = collect_events(&diag);
        let kinds: Vec<_> = events.iter().map(|v| v["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["oldest", "older", "current"]);
        assert_eq!(events[2]["shard"], EVENTS_FILE);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn bundle_export_redacts_a_seeded_log_token_and_home_path() {
        let root = tmp("seeded");
        let diag = root.join("diagnostics");
        fs::create_dir_all(&diag).unwrap();
        let secret = "sk-proj-Abcd1234efgh5678ijkl9012";
        let home = home_dir_string();
        let event = json!({
            "v": 1,
            "kind": "stderr",
            "line": format!("token {secret} home {home}"),
        });
        let mut line = serde_json::to_string(&event).unwrap();
        line.push('\n');
        fs::write(diag.join(EVENTS_FILE), line).unwrap();
        let doc = build_document(&input(&root));
        let text = serde_json::to_string(&doc).unwrap();
        assert!(!text.contains(secret), "{text}");
        assert!(!text.contains(&home), "{text}");
        assert_eq!(doc["events"][0]["kind"], "stderr");
        let _ = fs::remove_dir_all(root);
    }

    fn home_dir_string() -> String {
        if let Some(h) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            PathBuf::from(h).display().to_string()
        } else {
            "/home/alice".into()
        }
    }

    #[test]
    fn hidden_mode_document_has_null_health() {
        let root = tmp("hidden-health");
        let mut input = input(&root);
        input.health = Value::Null;
        let doc = build_document(&input);
        assert!(doc["health"].is_null());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn disk_only_export_reads_existing_shards() {
        let root = tmp("disk-only");
        let diag = root.join("diagnostics");
        fs::create_dir_all(&diag).unwrap();
        let event = json!({"v": 1, "kind": "state"});
        let mut line = serde_json::to_string(&event).unwrap();
        line.push('\n');
        fs::write(diag.join(EVENTS_FILE), line).unwrap();
        let out = export_bundle(&input(&root), None).unwrap().unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(out).unwrap()).unwrap();
        assert_eq!(doc["events"][0]["kind"], "state");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn compat_tuple_reads_the_build_resource() {
        let root = tmp("compat");
        let compat = json!({"npm": "0.1.0-rc.38", "python": "0.1.0rc22"});
        fs::write(
            root.join(COMPAT_FILE),
            serde_json::to_string(&compat).unwrap(),
        )
        .unwrap();
        let mut input = input(&root);
        input.resource_dir = Some(root.clone());
        let doc = build_document(&input);
        assert_eq!(doc["pylair"]["npm"], "0.1.0-rc.38");
        assert_eq!(doc["pylair"]["python"], "0.1.0rc22");
        assert_eq!(doc["pylair"]["crate"], env!("CARGO_PKG_VERSION"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn atomic_write_leaves_only_the_final_file() {
        let root = tmp("atomic");
        let target = root.join("bundle.json");
        write_atomic(&target, b"{\"ok\":true}\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"ok\":true}\n");
        let names: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["bundle.json"]);
        write_atomic(&target, b"{\"ok\":false}\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"ok\":false}\n");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn save_as_cancel_resolves_null() {
        let root = tmp("cancel");
        let chooser = |_dir: Option<PathBuf>, _name: String| None;
        let out = export_bundle(&input(&root), Some(&chooser)).unwrap();
        assert_eq!(out, None);
        assert!(!root.join("diagnostics").join(timestamped_name()).exists());
        let _ = fs::remove_dir_all(root);
    }
}
