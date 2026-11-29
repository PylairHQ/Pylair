//! Torn-line tolerant JSONL reading. A crash can leave a partial final
//! line, and two racing writers can tear a middle line in principle;
//! readers skip undecodable lines rather than failing. PR 4's CLI
//! reuses this helper.

use serde_json::Value;

/// Parse JSONL content, skipping trailing partial lines and any
/// undecodable line. Returns the decoded records in order.
pub fn parse_jsonl_tolerant(content: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            out.push(v);
        }
        // Undecodable lines (torn writes, partial final line) are
        // skipped by contract - never fatal to the reader.
    }
    out
}

/// Read a file tolerant of a missing file (empty) and torn lines.
pub fn read_jsonl_file(path: &std::path::Path) -> Vec<Value> {
    match std::fs::read_to_string(path) {
        Ok(content) => parse_jsonl_tolerant(&content),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn torn_final_line_skipped() {
        let content = "{\"a\":1}\n{\"b\":2}\n{\"c\":3";
        let recs = parse_jsonl_tolerant(content);
        assert_eq!(recs.len(), 2);
    }

    #[test]
    fn garbage_middle_line_skipped() {
        let content = "{\"a\":1}\nnot json at all\n{\"b\":2}\n";
        assert_eq!(parse_jsonl_tolerant(content).len(), 2);
    }
}
