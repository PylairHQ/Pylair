//! Conservative stderr redaction (decision 0015 section 1). Versioned so
//! support bundles can report exactly which rules produced a log.

use regex::Regex;
use std::sync::OnceLock;

pub const REDACTOR_VERSION: u32 = 2;

fn re(pattern: &str) -> &'static Regex {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    // Patterns are fixed literals; compile once through a small table.
    let v = RES.get_or_init(|| {
        [
            r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}",
            r"(?s)-----BEGIN [^-]+-----.*?-----END [^-]+-----",
            r"(?m)untrusted comment: signature from minisign[^\n]*\n(?:[A-Za-z0-9+/=]{20,}\n?)+",
            r"(?i)(^|[^A-Za-z0-9_-])(access[-_]token|refresh[-_]token|id[-_]token|api[-_]token|auth[-_]token|api[-_]key|apikey|access[-_]key|secret[-_]key|private[-_]key|client[-_]secret|set[-_]cookie|session[-_]?id|authorization|password|passwd|cookie|secret|session|token|key|pwd)\b(\s*[=:]\s*)([^\s,;&]+)",
            r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b",
            r"(?i)\b[A-Za-z]:[\\/]Users[\\/][^\\/\s:]+",
            r"/Users/[^/\s:]+",
            r"/home/[^/\s:]+",
            r"[A-Za-z][A-Za-z0-9+.-]*://[^\s/:@]+(?::[^\s/@]+)?@[A-Za-z0-9.-]+(?::[0-9]+)?(?:/[^\s]*)?",
            r"[A-Za-z][A-Za-z0-9+.-]*://[A-Za-z0-9.-]+(?::[0-9]+)?(?:/[^\s]*)?",
        ]
        .iter()
        .map(|p| Regex::new(p).expect("redactor regex compiles"))
        .collect()
    });
    let idx = match pattern {
        "bearer" => 0,
        "pem" => 1,
        "minisign" => 2,
        "credential" => 3,
        "email" => 4,
        "winhome" => 5,
        "machome" => 6,
        "linuxhome" => 7,
        "urlcred" => 8,
        "url" => 9,
        _ => unreachable!(),
    };
    &v[idx]
}

fn tokenish(input: &str) -> String {
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    let re = TOKEN.get_or_init(|| Regex::new(r"[A-Za-z0-9_+/.\\=-]{32,}").unwrap());
    re.replace_all(input, |caps: &regex::Captures<'_>| {
        redact_token_run(caps.get(0).unwrap().as_str())
    })
    .into_owned()
}

fn redact_token_run(run: &str) -> String {
    if !run.contains('/') && !run.contains('\\') {
        return if is_probably_token(run) {
            "<redacted>".to_string()
        } else {
            run.to_string()
        };
    }
    if !looks_path_shaped(run) && is_probably_token(run) {
        // Base64 secrets may themselves contain slashes. They do not look
        // like paths, so do not let path handling split them into pieces
        // short enough to escape the token test.
        return "<redacted>".to_string();
    }

    // Tracebacks and build logs contain long slash-separated paths. A path
    // made of ordinary short segments is not a high-entropy token, even
    // though the whole run spans several character classes. Test segments
    // independently so an actual long secret segment is still caught.
    let mut out = String::new();
    for part in run.split_inclusive(['/', '\\']) {
        let (segment, sep) = match part.chars().last() {
            Some('/') | Some('\\') => (&part[..part.len() - 1], &part[part.len() - 1..]),
            _ => (part, ""),
        };
        if is_probably_token(segment) {
            out.push_str("<redacted>");
        } else {
            out.push_str(segment);
        }
        out.push_str(sep);
    }
    out
}

fn looks_path_shaped(run: &str) -> bool {
    let parts: Vec<&str> = run.split(['/', '\\']).collect();
    if parts.len() < 2 {
        return false;
    }
    if parts.iter().any(|part| part.contains('.')) {
        return true;
    }
    let non_empty: Vec<&&str> = parts.iter().filter(|part| !part.is_empty()).collect();
    let ordinary = non_empty
        .iter()
        .filter(|part| {
            part.len() < 24
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        })
        .count();
    !non_empty.is_empty() && ordinary * 2 >= non_empty.len()
}

fn is_probably_token(s: &str) -> bool {
    // Plain hex digests and ordinary short identifiers are common in
    // normal logs and stay readable. Mixed alphabets, separators or base64
    // padding are the token shapes this rule exists for.
    if s.len() < 24 {
        return false;
    }
    let hexish = s.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if hexish {
        return false;
    }
    let mut lower = false;
    let mut upper = false;
    let mut digit = false;
    let mut symbol = false;
    for c in s.chars() {
        lower |= c.is_ascii_lowercase();
        upper |= c.is_ascii_uppercase();
        digit |= c.is_ascii_digit();
        symbol |= matches!(c, '_' | '+' | '/' | '.' | '=' | '-' | '\\');
    }
    let classes = [lower, upper, digit, symbol]
        .into_iter()
        .filter(|x| *x)
        .count();
    classes >= 3
}

fn credential_values(input: &str) -> String {
    re("credential")
        .replace_all(input, |caps: &regex::Captures<'_>| {
            format!("{}{}{}<redacted>", &caps[1], &caps[2], &caps[3])
        })
        .into_owned()
}

fn urls(input: &str) -> String {
    let strip = |caps: &regex::Captures<'_>| {
        let s = caps.get(0).unwrap().as_str();
        let Some(scheme_end) = s.find("://") else {
            return s.to_string();
        };
        let scheme = &s[..scheme_end];
        let rest = &s[scheme_end + 3..];
        let authority = rest.split('/').next().unwrap_or(rest);
        let hostport = authority.rsplit('@').next().unwrap_or(authority);
        format!("{scheme}://{hostport}")
    };
    let out = re("urlcred").replace_all(input, strip).into_owned();
    re("url").replace_all(&out, strip).into_owned()
}

/// Apply the version-2 rules in a stable order. PEM and signature blocks
/// go first so their tokens cannot survive piecemeal.
pub fn redact(input: &str) -> String {
    let mut s = re("pem").replace_all(input, "<redacted-pem>").into_owned();
    s = re("minisign")
        .replace_all(&s, "<redacted-minisign>")
        .into_owned();
    s = re("bearer")
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let text = caps.get(0).unwrap().as_str();
            let pos = text.find(char::is_whitespace).unwrap_or(6);
            format!("{} <redacted>", &text[..pos])
        })
        .into_owned();
    s = credential_values(&s);
    s = urls(&s);
    s = re("email").replace_all(&s, "<redacted-email>").into_owned();
    s = re("winhome").replace_all(&s, "<home>").into_owned();
    s = re("machome").replace_all(&s, "<home>").into_owned();
    s = re("linuxhome").replace_all(&s, "<home>").into_owned();
    tokenish(&s)
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redacts_each_rule() {
        assert_eq!(redact("Bearer abcdef123456789"), "Bearer <redacted>");
        assert!(redact("-----BEGIN KEY-----\nabc\n-----END KEY-----").contains("<redacted-pem>"));
        assert_eq!(redact("password=hunter2"), "password=<redacted>");
        assert_eq!(redact("api_token: abcdef"), "api_token: <redacted>");
        assert_eq!(redact("mail a@example.com"), "mail <redacted-email>");
        assert_eq!(redact("/home/alice/x"), "<home>/x");
        assert_eq!(redact("/Users/alice/x"), "<home>/x");
        assert_eq!(redact(r"C:\Users\alice\x"), r"<home>\x");
        assert_eq!(
            redact("https://user:pw@example.com/a?q=1"),
            "https://example.com"
        );
        assert_eq!(redact("https://example.com/a?q=1"), "https://example.com");
        let minisign = "untrusted comment: signature from minisign alice
AbCdEfGhIjKlMnOpQrSt+/=
";
        assert!(redact(minisign).contains("<redacted-minisign>"));
        assert_eq!(
            redact("tok Abcd1234_abcd-1234+abcdZ/1234=xyz"),
            "tok <redacted>"
        );
        assert_eq!(
            redact("jwt eyJhbGciOiJIUzI1NiJ9.eyJ1c2VyIjoiYSJ9.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJVadQssw5c"),
            "jwt <redacted>"
        );
        assert_eq!(
            redact("key sk-proj-Abcd1234efgh5678ijkl9012"),
            "key <redacted>"
        );
        assert_eq!(
            redact("secret Abcd1234+Efgh5678/Ijkl9012+Mnop3456"),
            "secret <redacted>"
        );
        assert_eq!(
            redact("path lib/python312/sitepackages/ordinarymodule/codecutils"),
            "path lib/python312/sitepackages/ordinarymodule/codecutils"
        );
    }

    #[test]
    fn redacts_fixed_credential_identifier_variants() {
        for (input, prefix) in [
            ("key=abc", "key="),
            ("API-KEY: abc", "API-KEY: "),
            ("apikey=abc", "apikey="),
            ("access_token=abc", "access_token="),
            ("refresh-token: abc", "refresh-token: "),
            ("client_secret=abc", "client_secret="),
            ("set-cookie: abc", "set-cookie: "),
            ("sessionid=abc", "sessionid="),
            ("Authorization: abc", "Authorization: "),
        ] {
            assert_eq!(redact(input), format!("{prefix}<redacted>"));
        }
    }

    #[test]
    fn python_traceback_keeps_paths_and_exception_names() {
        let input = r#"Traceback (most recent call last):
  File "/home/alice/app/main.py", line 8, in <module>
    backend_lookup()
  File "/home/alice/.venv/lib/python3.12/site-packages/numpy/core/_multiarray_umath.py", line 23, in backend_lookup
    return values[user_id]
KeyError: 'user_id'

During handling of the above exception, another exception occurred:
ValueError: ordinary user input is not a secret
"#;
        let expected = input.replace("/home/alice", "<home>");
        assert_eq!(redact(input), expected);
    }

    #[test]
    fn avoids_common_false_positives() {
        for s in [
            "ordinary sentences stay readable",
            "sha256 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "commit abc123",
            "uuid 123e4567-e89b-12d3-a456-426614174000",
            "KeyError: 'user_id'",
            "monkey: business",
            "keyboard: repeat rate",
            "sort_key=user_id",
            "sort-key=user_id",
            "ValueError: ordinary user input is not a secret",
        ] {
            assert_eq!(redact(s), s);
        }
    }
}
