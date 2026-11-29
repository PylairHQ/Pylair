//! `plugins.pylair.diagnostics` configuration (decision 0015 section 5).
//! Unknown keys fail deserialization - a typo'd knob must surface at
//! startup, not silently disable part of the privacy surface. Values
//! are clamped to small ranges so a typo cannot produce unbounded logs.

use serde::Deserialize;

/// stderr capture modes. `redacted` is the default: lines are recorded
/// after the section-1 redactor runs. `off` records nothing from stderr.
/// `full` is an explicit developer opt-in that skips redaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StderrMode {
    #[default]
    Redacted,
    Off,
    Full,
}

/// The diagnostics shard cap: at most this many bytes in the current
/// shard before rotation. Clamped to 64 KiB..=16 MiB.
pub const MAX_BYTES_MIN: u64 = 64 * 1024;
pub const MAX_BYTES_MAX: u64 = 16 * 1024 * 1024;
pub const MAX_BYTES_DEFAULT: u64 = 1024 * 1024;
/// Rotated shards retained besides the current one. Capped at 4.
pub const RETAINED_MAX: u32 = 4;
pub const RETAINED_DEFAULT: u32 = 1;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct DiagnosticsConfig {
    pub enabled: bool,
    pub stderr: StderrMode,
    pub max_bytes: u64,
    pub retained_files: u32,
    /// Gates app-defined events only (PR 2's `pylair.diagnostic`);
    /// parsed now, with nothing to gate until then. Never gates host
    /// lifecycle or update records.
    pub app_events: bool,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stderr: StderrMode::Redacted,
            max_bytes: MAX_BYTES_DEFAULT,
            retained_files: RETAINED_DEFAULT,
            app_events: true,
        }
    }
}

impl DiagnosticsConfig {
    /// Apply the documented clamps; returns what changed for logging.
    pub fn clamped(mut self) -> (Self, Vec<String>) {
        let mut notes = Vec::new();
        if self.max_bytes < MAX_BYTES_MIN {
            notes.push(format!(
                "maxBytes {} below minimum, clamped to {MAX_BYTES_MIN}",
                self.max_bytes
            ));
            self.max_bytes = MAX_BYTES_MIN;
        } else if self.max_bytes > MAX_BYTES_MAX {
            notes.push(format!(
                "maxBytes {} above maximum, clamped to {MAX_BYTES_MAX}",
                self.max_bytes
            ));
            self.max_bytes = MAX_BYTES_MAX;
        }
        if self.retained_files > RETAINED_MAX {
            notes.push(format!(
                "retainedFiles {} above maximum, clamped to {RETAINED_MAX}",
                self.retained_files
            ));
            self.retained_files = RETAINED_MAX;
        }
        (self, notes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_decision() {
        let c = DiagnosticsConfig::default();
        assert!(c.enabled);
        assert_eq!(c.stderr, StderrMode::Redacted);
        assert_eq!(c.max_bytes, 1048576);
        assert_eq!(c.retained_files, 1);
        assert!(c.app_events);
    }

    #[test]
    fn parses_documented_shape() {
        let c: DiagnosticsConfig = serde_json::from_str(
            r#"{"enabled":true,"stderr":"full","maxBytes":2097152,"retainedFiles":2,"appEvents":false}"#,
        )
        .unwrap();
        assert_eq!(c.stderr, StderrMode::Full);
        assert_eq!(c.max_bytes, 2097152);
        assert!(!c.app_events);
    }

    #[test]
    fn unknown_key_fails_naming_it() {
        let err = serde_json::from_str::<DiagnosticsConfig>(r#"{"maxbytes": 5}"#).unwrap_err();
        assert!(
            err.to_string().contains("maxbytes"),
            "error names the key: {err}"
        );
    }

    #[test]
    fn bad_stderr_value_fails() {
        let err =
            serde_json::from_str::<DiagnosticsConfig>(r#"{"stderr":"sometimes"}"#).unwrap_err();
        assert!(err.to_string().contains("sometimes") || err.to_string().contains("variant"));
    }

    #[test]
    fn clamps_applied() {
        let (c, notes) = DiagnosticsConfig {
            max_bytes: 10,
            retained_files: 99,
            ..Default::default()
        }
        .clamped();
        assert_eq!(c.max_bytes, MAX_BYTES_MIN);
        assert_eq!(c.retained_files, RETAINED_MAX);
        assert_eq!(notes.len(), 2);
    }
}
