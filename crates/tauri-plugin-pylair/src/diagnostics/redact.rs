//! The stderr redactor (decision 0015 section 1): conservative,
//! hand-rolled scanners - the crate carries no regex dependency and the
//! rules here are small enough to write directly. Redaction is a
//! mitigation, not proof: Python can print user data in a shape no rule
//! recognizes, which the privacy copy says plainly.
//!
//! Rule ordering matters: URLs first (their query strings would
//! otherwise trip the credential-pair rule in unhelpful shapes), then
//! PEM markers, bearer tokens, credential pairs, emails, home paths,
//! and finally the entropy catch-all. `RULES_VERSION` is reported in
//! the support bundle so a reader knows what transformation ran.

/// Bumped when any rule changes shape; the bundle records it.
pub const RULES_VERSION: u32 = 1;

const REDACTED: &str = "<redacted>";

/// Redact one stderr line. Pure and allocation-light: most lines pass
/// through untouched (the scanners bail on the first byte that can't
/// start their pattern).
pub fn redact_line(line: &str) -> String {
    let mut s = line.to_string();
    s = redact_urls(&s);
    s = redact_pem(&s);
    s = redact_bearer(&s);
    s = redact_credential_pairs(&s);
    s = redact_emails(&s);
    s = redact_home_paths(&s);
    s = redact_token_shaped(&s);
    s
}

// ---- URLs: truncated to origin ----------------------------------------

/// `scheme://[userinfo@]host[:port]` survives; everything after the
/// origin becomes `/<truncated>`. Userinfo is part of what must never
/// survive, so it is stripped from the kept origin itself.
fn redact_urls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let Some(pos) = find_scheme(rest) else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        // The scheme itself, then authority up to the first path/query
        // delimiter or whitespace.
        let scheme_end = after.find("://").unwrap() + 3;
        let bytes = after.as_bytes();
        let mut auth_end = scheme_end;
        while auth_end < bytes.len() {
            let c = bytes[auth_end];
            if c == b'/' || c == b'?' || c == b'#' || c.is_ascii_whitespace() {
                break;
            }
            auth_end += 1;
        }
        let authority = &after[scheme_end..auth_end];
        // Strip userinfo: everything up to the last '@' in the authority.
        let host = match authority.rfind('@') {
            Some(at) => &authority[at + 1..],
            None => authority,
        };
        out.push_str(&after[..scheme_end]);
        out.push_str(host);
        // Anything after the authority (path, query, fragment) is dropped
        // with a visible marker, consuming up to the next whitespace.
        let trailing = &after[auth_end..];
        if !trailing.is_empty() {
            out.push_str("/<truncated>");
            let skip = trailing.find(char::is_whitespace).unwrap_or(trailing.len());
            rest = &trailing[skip..];
        } else {
            rest = trailing;
        }
    }
}

/// Find the start of `xxx://` with a plausible scheme, or None.
fn find_scheme(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let mut j = i + 1;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric()
                    || bytes[j] == b'+'
                    || bytes[j] == b'-'
                    || bytes[j] == b'.')
            {
                j += 1;
            }
            if j + 2 < bytes.len() && j - i >= 2 && &bytes[j..j + 3] == b"://" {
                return Some(i);
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    None
}

// ---- PEM blocks --------------------------------------------------------

/// A line carrying a PEM boundary marker is redacted whole; the base64
/// body lines are caught by the entropy rule.
fn redact_pem(s: &str) -> String {
    if s.contains("-----BEGIN") || s.contains("-----END") {
        "<redacted-pem>".to_string()
    } else {
        s.to_string()
    }
}

// ---- bearer tokens ------------------------------------------------------

fn redact_bearer(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    let mut rest_lower = lower.as_str();
    let mut consumed = 0usize;
    while let Some(pos) = rest_lower.find("bearer ") {
        let start = pos + "bearer ".len();
        out.push_str(&rest[..start]);
        let token_start = start;
        let mut end = token_start;
        let bytes = rest.as_bytes();
        while end < bytes.len() && is_token_byte(bytes[end]) {
            end += 1;
        }
        if end - token_start >= 8 {
            out.push_str(REDACTED);
        } else {
            out.push_str(&rest[token_start..end]);
        }
        consumed += end;
        rest = &rest[end..];
        rest_lower = &rest_lower[end..];
    }
    out.push_str(rest);
    let _ = consumed;
    out
}

// ---- credential-named key=value / key: value ---------------------------

const CREDENTIAL_KEYS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
    "cookie",
    "api_key",
    "apikey",
    "api-key",
    "key",
];

fn redact_credential_pairs(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let bytes = lower.as_bytes();
    let orig = s.as_bytes();
    let mut last_copy = 0usize;
    while i < bytes.len() {
        // A key must start at a word boundary: start of line or after a
        // non-identifier byte.
        let boundary = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary && bytes[i].is_ascii_alphabetic() {
            let mut j = i;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
            {
                j += 1;
            }
            let word = &lower[i..j];
            if CREDENTIAL_KEYS.contains(&word) {
                // Skip whitespace then require '=' or ':'.
                let mut k = j;
                while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
                    k += 1;
                }
                if k < bytes.len() && (bytes[k] == b'=' || bytes[k] == b':') {
                    let mut v = k + 1;
                    while v < bytes.len() && (bytes[v] == b' ' || bytes[v] == b'\t') {
                        v += 1;
                    }
                    let val_start = v;
                    while v < bytes.len()
                        && !bytes[v].is_ascii_whitespace()
                        && bytes[v] != b','
                        && bytes[v] != b';'
                    {
                        v += 1;
                    }
                    let value_word = &lower[val_start..v];
                    if v > val_start && value_word != "bearer" && !value_word.starts_with('<') {
                        // Rebuild: everything before the value, then redacted.
                        out.push_str(&s[last_copy..val_start]);
                        out.push_str(REDACTED);
                        last_copy = v;
                        i = v;
                        continue;
                    }
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
        let _ = orig;
    }
    out.push_str(&s[last_copy..]);
    out
}

// ---- emails --------------------------------------------------------------

fn redact_emails(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last_copy = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' && i > 0 && i + 1 < bytes.len() {
            // Scan back over the local part.
            let mut start = i;
            while start > 0 && is_email_local(bytes[start - 1]) {
                start -= 1;
            }
            // Scan forward over domain labels.
            let mut end = i + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'.' || bytes[end] == b'-')
            {
                end += 1;
            }
            let domain = &s[i + 1..end];
            let plausible = start < i
                && domain.contains('.')
                && domain.len() >= 4
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && domain.is_ascii();
            if plausible {
                out.push_str(&s[last_copy..start]);
                out.push_str("<redacted-email>");
                last_copy = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[last_copy..]);
    out
}

fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

// ---- home-directory paths -------------------------------------------------

/// `/Users/<name>`, `/home/<name>`, `X:\Users\<name>` / `X:/Users/<name>`
/// all collapse the user directory to a stable `<home>` placeholder.
fn redact_home_paths(s: &str) -> String {
    let mut out = s.to_string();
    out = redact_home_prefix(&out, "/Users/");
    out = redact_home_prefix(&out, "/home/");
    // Windows forms per drive letter.
    for drive in b'A'..=b'Z' {
        for sep in ['\\', '/'] {
            let prefix = format!("{}:{}Users{}", drive as char, sep, sep);
            out = redact_home_prefix(&out, &prefix);
        }
    }
    out
}

fn redact_home_prefix(s: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find(prefix) {
        // The prefix must start a path: at line start or after whitespace,
        // quote, or paren - otherwise it is mid-word text, not a path.
        let before_ok = pos == 0
            || rest[..pos]
                .chars()
                .last()
                .is_some_and(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '='));
        if !before_ok {
            out.push_str(&rest[..pos + prefix.len()]);
            rest = &rest[pos + prefix.len()..];
            continue;
        }
        out.push_str(&rest[..pos]);
        out.push_str("<home>");
        // Skip the user name component: up to the next separator or whitespace.
        let after = &rest[pos + prefix.len()..];
        let skip = after
            .find(|c: char| c == '/' || c == '\\' || c.is_whitespace())
            .unwrap_or(after.len());
        rest = &after[skip..];
    }
    out.push_str(rest);
    out
}

// ---- long token-shaped strings --------------------------------------------

/// 32+ byte runs of token alphabet with real entropy shape: mixed case
/// or digits-plus-letters with base64 symbols. Pure lowercase hex is
/// NOT redacted: in practice that is a git sha or content hash, which
/// is harmless and useful in a diagnostics log.
fn redact_token_shaped(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last_copy = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if is_token_byte(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_token_byte(bytes[i]) {
                i += 1;
            }
            let run = &s[start..i];
            if run.len() >= 32 && looks_like_secret(run) {
                // Token runs must stand alone-ish: bounded by non-token
                // bytes already guaranteed by the scan. Replace.
                out.push_str(&s[last_copy..start]);
                out.push_str(REDACTED);
                last_copy = i;
            }
        } else {
            i += 1;
        }
    }
    out.push_str(&s[last_copy..]);
    out
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-')
}

/// Hex lowercase (or hex in general) is a hash, not a token, in log
/// lines. Real entropy tokens mix case or carry base64 symbols.
fn looks_like_secret(run: &str) -> bool {
    let bytes = run.as_bytes();
    let all_hex = bytes.iter().all(|b| b.is_ascii_hexdigit());
    if all_hex {
        return false;
    }
    let has_upper = bytes.iter().any(|b| b.is_ascii_uppercase());
    let has_lower = bytes.iter().any(|b| b.is_ascii_lowercase());
    let has_digit = bytes.iter().any(|b| b.is_ascii_digit());
    let has_symbol = bytes.iter().any(|b| matches!(b, b'+' | b'/' | b'=' | b'_'));
    // Mixed-case alnum, or letters+digits with base64 symbols: entropy.
    (has_upper && has_lower) || (has_symbol && (has_upper || has_lower) && has_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_token_redacted() {
        assert_eq!(
            redact_line("Authorization: Bearer abcdef1234567890xyz"),
            "Authorization: Bearer <redacted>"
        );
    }

    #[test]
    fn pem_marker_lines_redacted_whole() {
        assert_eq!(redact_line("-----BEGIN PRIVATE KEY-----"), "<redacted-pem>");
        assert_eq!(
            redact_line("see -----END CERTIFICATE----- done"),
            "<redacted-pem>"
        );
    }

    #[test]
    fn credential_pairs_redacted() {
        assert_eq!(redact_line("token=abc123"), "token=<redacted>");
        assert_eq!(redact_line("password: hunter2"), "password: <redacted>");
        assert_eq!(
            redact_line("connecting with secret = xyzzy now"),
            "connecting with secret = <redacted> now"
        );
    }

    #[test]
    fn emails_redacted() {
        assert_eq!(
            redact_line("user alber@example.com signed in"),
            "user <redacted-email> signed in"
        );
    }

    #[test]
    fn home_paths_redacted_all_os_forms() {
        assert_eq!(
            redact_line("open /Users/alber/project/file.txt failed"),
            "open <home>/project/file.txt failed"
        );
        assert_eq!(
            redact_line("open /home/alber/project/file.txt failed"),
            "open <home>/project/file.txt failed"
        );
        assert_eq!(
            redact_line("open C:\\Users\\alber\\project\\file.txt failed"),
            "open <home>\\project\\file.txt failed"
        );
    }

    #[test]
    fn urls_truncated_to_origin() {
        assert_eq!(
            redact_line("GET https://api.example.com/v1/models?key=abc failed"),
            "GET https://api.example.com/<truncated> failed"
        );
        assert_eq!(
            redact_line("POST https://user:pw@example.com/x/y done"),
            "POST https://example.com/<truncated> done"
        );
    }

    #[test]
    fn long_tokens_redacted() {
        // Mixed-case base64-ish, 44 chars.
        assert_eq!(
            redact_line("sig Ab1Cd2Ef3Gh4Ij5Kl6Mn7Op8Qr9St0Uv1Wx2Yz34 here"),
            "sig <redacted> here"
        );
    }

    #[test]
    fn minisign_shaped_lines_redacted() {
        // Minisign signature bodies are long mixed-case base64.
        let sig = format!("RWQ2{}", "aB3cD4eF5gH6iJ7kL8mN9oP0qR1sT2uV3wX4yZ5678");
        assert!(redact_line(&sig).contains(REDACTED));
    }

    // ---- false positives: these must pass through untouched ----

    #[test]
    fn ordinary_sentences_untouched() {
        let line = "worker 2 restarted after a clean shutdown in 14 ms";
        assert_eq!(redact_line(line), line);
    }

    #[test]
    fn hex_hashes_untouched() {
        // A 40-char lowercase hex git sha is a hash, not a token.
        let line = "update pinned at a1b2c3d4e5f60718293a4b5c6d7e8f9a0b1c2d3f verified";
        assert_eq!(redact_line(line), line);
    }

    #[test]
    fn short_ids_untouched() {
        let line = "task id a1b2c3 finished, worker w4 idle";
        assert_eq!(redact_line(line), line);
    }

    #[test]
    fn non_credential_keys_untouched() {
        let line = "mode=fast count=42 result=ok";
        assert_eq!(redact_line(line), line);
    }

    #[test]
    fn plain_paths_untouched() {
        // Paths outside home dirs stay (they are normalized at bundle time).
        let line = "read /opt/app/resources/backend/app.py ok";
        assert_eq!(redact_line(line), line);
    }

    #[test]
    fn bare_hosts_untouched() {
        let line = "connecting to example.com port 443";
        assert_eq!(redact_line(line), line);
    }
}
