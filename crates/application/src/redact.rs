//! Pattern-based sanitizing of text that may reach logs, the journal, errors
//! or tool output (INV-5).
//!
//! Adapters that hold a secret also redact *by value* at the source. This
//! module is the second line: it removes things that look like credentials
//! and bounds the length of untrusted text (SEC-05).

const MAX_LEN: usize = 600;
pub const REDACTED: &str = "[REDACTED]";

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '+' | '/' | '=')
}

/// Keys whose value is always hidden, in `key=value`, `key: value` or JSON
/// `"key":"value"` form. Compared case-insensitively, ignoring `-` and `_`.
const SENSITIVE_KEYS: [&str; 10] = [
    "secretkey",
    "scwsecretkey",
    "accesskey",
    "scwaccesskey",
    "apikey",
    "token",
    "password",
    "authorization",
    "bearer",
    "secret",
];

fn normalized_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_sensitive_key(raw: &str) -> bool {
    let k = normalized_key(raw);
    SENSITIVE_KEYS.iter().any(|s| k.ends_with(s))
}

/// Looks like a Scaleway access key: `SCW` followed by 17 uppercase
/// alphanumerics.
fn is_access_key(word: &str) -> bool {
    word.len() == 20
        && word.starts_with("SCW")
        && word[3..]
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// Sanitize one piece of text.
pub fn sanitize(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len().min(MAX_LEN + 16));
    let mut i = 0;
    let mut hide_next_value = false;
    while i < chars.len() {
        let c = chars[i];
        if c.is_control() && c != '\n' && c != '\t' {
            // Control characters from untrusted output never reach a terminal.
            out.push(' ');
            i += 1;
            continue;
        }
        if is_token_char(c) {
            let start = i;
            while i < chars.len() && is_token_char(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            // `key=value` inside one token run.
            if let Some((k, v)) = word.split_once('=')
                && is_sensitive_key(k)
                && !v.is_empty()
            {
                out.push_str(k);
                out.push('=');
                out.push_str(REDACTED);
                hide_next_value = false;
                continue;
            }
            if hide_next_value {
                if is_sensitive_key(&word) {
                    // e.g. `Authorization: Bearer <token>`: stay armed.
                    out.push_str(&word);
                } else {
                    out.push_str(REDACTED);
                    hide_next_value = false;
                }
                continue;
            }
            if is_access_key(&word) {
                out.push_str(REDACTED);
                continue;
            }
            let key_part = word.trim_end_matches('=');
            if is_sensitive_key(key_part) {
                // Value follows after separators (`: `, `=`, `":"`, space).
                hide_next_value = true;
            }
            out.push_str(&word);
            continue;
        }
        // Separators keep `hide_next_value` armed; anything else disarms it.
        if !matches!(c, ':' | ' ' | '"' | '\'' | '\t') {
            hide_next_value = false;
        }
        out.push(c);
        i += 1;
    }
    truncate(&out)
}

fn truncate(s: &str) -> String {
    if s.chars().count() <= MAX_LEN {
        return s.to_owned();
    }
    let mut t: String = s.chars().take(MAX_LEN).collect();
    t.push_str("… [truncated]");
    t
}

/// Replace every occurrence of the given secret values.
pub fn redact_values(input: &str, secrets: &[&str]) -> String {
    let mut out = input.to_owned();
    for s in secrets {
        if s.len() >= 4 {
            out = out.replace(s, REDACTED);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_key_value_pairs() {
        let s = sanitize("env SCW_SECRET_KEY=3f2b6c1e-aaaa-bbbb-cccc-000000000000 failed");
        assert!(!s.contains("3f2b6c1e"));
        assert!(s.contains("SCW_SECRET_KEY=[REDACTED]"));
    }

    #[test]
    fn hides_bearer_tokens_and_json_values() {
        let s = sanitize("Authorization: Bearer abc.def-123");
        assert!(!s.contains("abc.def-123"), "{s}");
        let s = sanitize(r#"{"api_key": "sk-live-9999", "name": "x"}"#);
        assert!(!s.contains("sk-live-9999"), "{s}");
        assert!(s.contains("\"name\": \"x\""), "{s}");
        let s = sanitize("password: hunter2 and more");
        assert!(!s.contains("hunter2"));
        assert!(s.contains("and more"));
    }

    #[test]
    fn hides_scaleway_access_keys() {
        let s = sanitize("key SCWABCDEFGHJKMNPQRST was rejected");
        assert!(!s.contains("SCWABCDEFGHJKMNPQRST"));
        assert!(s.contains("was rejected"));
    }

    #[test]
    fn keeps_ordinary_text_and_resource_ids() {
        let text = "server 11111111-2222-3333-4444-555555555555 is out of stock";
        assert_eq!(sanitize(text), text);
    }

    #[test]
    fn bounds_length_and_strips_control_characters() {
        let long = "a ".repeat(2_000);
        assert!(sanitize(&long).chars().count() < 700);
        assert!(!sanitize("ok\u{1b}[31mred").contains('\u{1b}'));
    }

    #[test]
    fn redacts_by_value() {
        assert_eq!(
            redact_values("token is s3cr3t-value here", &["s3cr3t-value"]),
            "token is [REDACTED] here"
        );
    }
}
