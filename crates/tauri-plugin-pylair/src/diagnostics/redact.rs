//! Conservative stderr redaction (decision 0015 section 1). Versioned so
//! support bundles can report exactly which rules produced a log.

use regex::Regex;
use std::sync::OnceLock;

pub const REDACTOR_VERSION: u32 = 1;

fn re(pattern: &str) -> &'static Regex {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    // Patterns are fixed literals; compile once through a small table.
    let v = RES.get_or_init(|| {
        [
            r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}",
            r"(?s)-----BEGIN [^-]+-----.*?-----END [^-]+-----",
            r"(?m)untrusted comment: signature from minisign[^\n]*\n(?:[A-Za-z0-9+/=]{20,}\n?)+",
            r"(?i)\b(?:[A-Za-z0-9_.-]*(?:token|secret|password|authorization|cookie|key)[A-Za-z0-9_.-]*)\s*=\s*[^\s,;&]+",
            r"(?i)\b(?:[A-Za-z0-9_.-]*(?:token|secret|password|authorization|cookie|key)[A-Za-z0-9_.-]*)\s*:\s*[^\s,;&]+",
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
        "cred_eq" => 3,
        "cred_colon" => 4,
        "email" => 5,
        "winhome" => 6,
        "machome" => 7,
        "linuxhome" => 8,
        "urlcred" => 9,
        "url" => 10,
        _ => unreachable!(),
    };
    &v[idx]
}

fn tokenish(input: &str) -> String {
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    let re = TOKEN.get_or_init(|| Regex::new(r"[A-Za-z0-9_+/.=-]{32,}").unwrap());
    re.replace_all(input, |caps: &regex::Captures<'_>| {
        let s = caps.get(0).unwrap().as_str();
        if is_probably_token(s) {
            "<redacted>".to_string()
        } else {
            s.to_string()
        }
    })
    .into_owned()
}

fn is_probably_token(s: &str) -> bool {
    // Plain hex digests and ordinary short identifiers are common in
    // normal logs and stay readable. Mixed alphabets, separators or base64
    // padding are the token shapes this rule exists for.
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
        symbol |= matches!(c, '_' | '+' | '/' | '.' | '=' | '-');
    }
    let classes = [lower, upper, digit, symbol]
        .into_iter()
        .filter(|x| *x)
        .count();
    classes >= 3
}

fn credential_values(input: &str) -> String {
    let mut out = re("cred_eq")
        .replace_all(input, |caps: &regex::Captures<'_>| {
            let s = caps.get(0).unwrap().as_str();
            match s.find('=') {
                Some(i) => format!("{}=<redacted>", &s[..i]),
                None => "<redacted>".to_string(),
            }
        })
        .into_owned();
    out = re("cred_colon")
        .replace_all(&out, |caps: &regex::Captures<'_>| {
            let s = caps.get(0).unwrap().as_str();
            match s.find(':') {
                Some(i) => format!("{}: <redacted>", &s[..i]),
                None => "<redacted>".to_string(),
            }
        })
        .into_owned();
    out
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

/// Apply the version-1 rules in a stable order. PEM and signature blocks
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
            redact("tok Abcd1234_abcd-1234+abcd/1234=xyz"),
            "tok <redacted>"
        );
    }

    #[test]
    fn avoids_common_false_positives() {
        for s in [
            "ordinary sentences stay readable",
            "sha256 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "commit abc123",
            "uuid 123e4567-e89b-12d3-a456-426614174000",
        ] {
            assert_eq!(redact(s), s);
        }
    }
}
