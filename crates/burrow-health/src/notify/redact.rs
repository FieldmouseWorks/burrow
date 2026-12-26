//! Narrow secret redaction for owner notices and diagnostics before they leave
//! the machine (e.g. GitHub issues via `burrow-notify`).
//!
//! Redacts actual credential material (PEM private keys, URL userinfo,
//! `Bearer`/`Basic` auth headers, known API token prefixes, JWTs, and
//! sensitive URL query parameters) while leaving Nix store paths, hostnames,
//! and ordinary operational diagnostics untouched.

const REDACTED: &str = "<redacted>";
const REDACTED_KEY: &str = "<redacted-private-key>";

const TOKEN_PREFIXES: &[&str] = &[
    "github_pat_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "sk-ant-",
    "sk-proj-",
    "sk-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "AKIA",
    "ASIA",
    "tskey-",
    "ntfy_",
    "glpat-",
    "npm_",
];

const SENSITIVE_PARAMS: &[&str] = &[
    "access_token",
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "passwd",
    "auth",
    "key",
];

/// Return `text` with embedded credentials redacted.
pub fn redact(text: &str) -> String {
    let text = redact_pem_blocks(text);
    let text = redact_url_credentials(&text);
    let text = redact_query_secrets(&text);
    let text = redact_auth_headers(&text);
    let text = redact_jwts(&text);
    redact_token_prefixes(&text)
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn is_b64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric() && bytes[idx - 1] != b'_'
}

fn redact_pem_blocks(text: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let after_begin = &rest[start..];
        let rest_header = &after_begin[BEGIN.len()..];
        let Some(second_dashes) = rest_header.find("-----") else {
            break;
        };
        let label = &rest_header[..second_dashes];
        let header_len = BEGIN.len() + second_dashes + 5;
        if !label.contains("PRIVATE KEY") {
            out.push_str(&rest[..start + header_len]);
            rest = &rest[start + header_len..];
            continue;
        }
        out.push_str(&rest[..start]);
        out.push_str(REDACTED_KEY);
        let end_marker = format!("-----END {label}-----");
        if let Some(end) = after_begin.find(&end_marker) {
            rest = &after_begin[end + end_marker.len()..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn redact_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(rel) = text[i..].find("://") {
            let scheme_end = i + rel;
            let auth_start = scheme_end + 3;
            let mut end = auth_start;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b'/' | b'?' | b'#' | b'"' | b'<' | b'>')
            {
                end += 1;
            }
            let authority = &text[auth_start..end];
            if let Some(at) = authority.rfind('@') {
                let userinfo = &authority[..at];
                if !userinfo.is_empty() && userinfo.contains(':') {
                    out.push_str(&text[i..auth_start]);
                    out.push_str(REDACTED);
                    out.push_str(&text[auth_start + at..end]);
                    i = end;
                    continue;
                }
            }
            out.push_str(&text[i..auth_start]);
            i = auth_start;
        } else {
            out.push_str(&text[i..]);
            break;
        }
    }
    out
}

fn redact_query_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'?' | b'&') {
            let enclosing = enclosing_delimiter_before(bytes, i);
            out.push(bytes[i] as char);
            i += 1;
            let rest = &text[i..];
            if let Some((param, val_len)) = match_sensitive_param(rest, enclosing) {
                out.push_str(&text[i..i + param.len() + 1]);
                out.push_str(REDACTED);
                i += param.len() + 1 + val_len;
                continue;
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// If the token containing `pos` started immediately after `(` or `'`, return
/// its matching closing byte (`)` or `'`).
fn enclosing_delimiter_before(bytes: &[u8], pos: usize) -> Option<u8> {
    let mut start = pos;
    while start > 0 && !bytes[start - 1].is_ascii_whitespace() {
        start -= 1;
    }
    match bytes.get(start).copied() {
        Some(b'(') => Some(b')'),
        Some(b'\'') => Some(b'\''),
        _ => None,
    }
}

fn match_sensitive_param(rest: &str, enclosing: Option<u8>) -> Option<(&'static str, usize)> {
    let bytes = rest.as_bytes();
    for &param in SENSITIVE_PARAMS {
        let len = param.len();
        if bytes.len() > len
            && rest.is_char_boundary(len)
            && rest[..len].eq_ignore_ascii_case(param)
            && bytes[len] == b'='
        {
            let mut end = len + 1;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b'&' | b'#' | b'"' | b'<' | b'>')
            {
                end += 1;
            }
            // Preserve a single trailing closing delimiter only when the
            // enclosing URL token actually began with its matching opener.
            if let Some(close) = enclosing
                && end > len + 1
                && bytes[end - 1] == close
            {
                let at_boundary = end == bytes.len()
                    || bytes[end].is_ascii_whitespace()
                    || matches!(bytes[end], b',' | b';' | b'.' | b'>');
                if at_boundary {
                    end -= 1;
                }
            }
            let val = &rest[len + 1..end];
            if !val.is_empty() && val != REDACTED {
                return Some((param, end - (len + 1)));
            }
        }
    }
    None
}

fn redact_auth_headers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_word_boundary_before(bytes, i) {
            let mut matched = None;
            for scheme in ["Bearer", "Basic"] {
                let len = scheme.len();
                if i + len < bytes.len()
                    && text.is_char_boundary(i + len)
                    && text[i..i + len].eq_ignore_ascii_case(scheme)
                    && matches!(bytes[i + len], b' ' | b'\t')
                {
                    let mut val_start = i + len;
                    while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
                        val_start += 1;
                    }
                    let mut val_end = val_start;
                    while val_end < bytes.len()
                        && (is_token_byte(bytes[val_end])
                            || matches!(bytes[val_end], b'+' | b'/' | b'='))
                    {
                        val_end += 1;
                    }
                    if val_end - val_start >= 8 {
                        matched = Some((val_start, val_end));
                        break;
                    }
                }
            }
            if let Some((val_start, val_end)) = matched {
                out.push_str(&text[i..val_start]);
                out.push_str(REDACTED);
                i = val_end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_jwts(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if text[i..].starts_with("eyJ")
            && is_word_boundary_before(bytes, i)
            && let Some(end) = jwt_end(bytes, i)
        {
            out.push_str(REDACTED);
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn jwt_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    for seg in 0..3 {
        let seg_start = pos;
        while pos < bytes.len() && is_b64url_byte(bytes[pos]) {
            pos += 1;
        }
        if pos - seg_start < 8 {
            return None;
        }
        if seg < 2 {
            if pos >= bytes.len() || bytes[pos] != b'.' {
                return None;
            }
            pos += 1;
        }
    }
    Some(pos)
}

fn redact_token_prefixes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_word_boundary_before(bytes, i)
            && let Some(end) = match_token_prefix(text, bytes, i)
        {
            out.push_str(REDACTED);
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_token_prefix(text: &str, bytes: &[u8], i: usize) -> Option<usize> {
    for &prefix in TOKEN_PREFIXES {
        if text[i..].starts_with(prefix) {
            let body_start = i + prefix.len();
            let mut end = body_start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            if end - body_start >= 12 {
                return Some(end);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets_without_mangling_normal_notices() {
        let normal = "box tried to boot /nix/store/0123456789abcdef0123456789abcdef-nixos-system-box-26.05 and check:github failed (HTTP 503).";
        assert_eq!(redact(normal), normal);

        assert_eq!(
            redact("push failed: https://alice:s3cr3tpass@github.com/org/repo.git"),
            "push failed: https://<redacted>@github.com/org/repo.git"
        );
        assert_eq!(
            redact("push failed: https://alice:p'a)ss@github.com/org/repo.git"),
            "push failed: https://<redacted>@github.com/org/repo.git"
        );
        let jwt = [
            "eyJ",
            "hbGciOiJIUzI1NiJ9.",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
            "signature12345",
        ]
        .concat();
        assert_eq!(
            redact(&format!("Authorization: {} {jwt}", "Bearer")),
            "Authorization: Bearer <redacted>"
        );
        assert_eq!(
            redact(&format!("raw jwt {jwt} here")),
            "raw jwt <redacted> here"
        );
        let gh_tok = ["ghp_", "1234567890abcdef123456"].concat();
        let ts_tok = ["tskey-auth-", "k1234567890abcdef"].concat();
        assert_eq!(
            redact(&format!("leaked {gh_tok} and {ts_tok}")),
            "leaked <redacted> and <redacted>"
        );
        assert_eq!(
            redact("GET https://example.com/hook?token=abc'123)45&foo=bar&api_key=xyz987"),
            "GET https://example.com/hook?token=<redacted>&foo=bar&api_key=<redacted>"
        );
        assert_eq!(
            redact("(https://example.com/hook?token=secret99)"),
            "(https://example.com/hook?token=<redacted>)"
        );
        assert_eq!(
            redact("'https://example.com/hook?token=secret99'"),
            "'https://example.com/hook?token=<redacted>'"
        );
        assert_eq!(
            redact("GET https://example.com/hook?token=abc)"),
            "GET https://example.com/hook?token=<redacted>"
        );
        assert_eq!(
            redact("GET https://example.com/hook?token=)"),
            "GET https://example.com/hook?token=<redacted>"
        );
        let pem = [
            "err:\n-----",
            "BEGIN RSA PRIVATE KEY",
            "-----\n",
            "MIIE",
            "owIBAAKCAQEA\n-----",
            "END RSA PRIVATE KEY",
            "-----\ndone",
        ]
        .concat();
        assert_eq!(redact(&pem), "err:\n<redacted-private-key>\ndone");
    }
}
