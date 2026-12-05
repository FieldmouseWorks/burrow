//! Lightweight line-numbered Rust lexer for `burrow-house role-policy`.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TokKind {
    Ident(String),
    Str(String),
    ColonColon,
    EqEq,
    NotEq,
    FatArrow,
    Punct(char),
}

#[derive(Clone, Debug)]
pub(crate) struct Tok {
    pub(crate) kind: TokKind,
    pub(crate) line: usize,
}

impl Tok {
    pub(crate) fn is_ident(&self, s: &str) -> bool {
        matches!(&self.kind, TokKind::Ident(id) if id == s)
    }

    pub(crate) fn as_ident(&self) -> Option<&str> {
        match &self.kind {
            TokKind::Ident(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match &self.kind {
            TokKind::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn is_punct(&self, c: char) -> bool {
        self.kind == TokKind::Punct(c)
    }
}

pub(crate) fn find_top_level_punct(
    tokens: &[Tok],
    start: usize,
    target: char,
    stop_at: &[char],
) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(start) {
        if depth == 0 && tok.is_punct(target) {
            return Some(idx);
        }
        if depth == 0 && stop_at.iter().any(|c| tok.is_punct(*c)) {
            return None;
        }
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn find_matching(
    tokens: &[Tok],
    open_idx: usize,
    open: char,
    close: char,
) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok.is_punct(open) {
            depth += 1;
        } else if tok.is_punct(close) {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

pub(crate) fn tokenize(src: &str) -> Vec<Tok> {
    let b = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < b.len() {
        let ch = b[i];
        if ch == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i..].starts_with(b"/*") {
            let (next, added) = skip_block_comment(b, i);
            i = next;
            line += added;
            continue;
        }
        if let Some((val, next, added)) = lex_raw_string(b, i) {
            tokens.push(Tok {
                kind: TokKind::Str(val),
                line,
            });
            i = next;
            line += added;
            continue;
        }
        if ch == b'"' || ((ch == b'b' || ch == b'c') && b.get(i + 1) == Some(&b'"')) {
            let start = if ch == b'"' { i } else { i + 1 };
            let (val, next, added) = lex_quoted_string(b, start);
            tokens.push(Tok {
                kind: TokKind::Str(val),
                line,
            });
            i = next;
            line += added;
            continue;
        }
        if ch == b'\'' || (ch == b'b' && b.get(i + 1) == Some(&b'\'')) {
            let start = if ch == b'\'' { i } else { i + 1 };
            if let Some(next) = skip_char_literal(b, start) {
                i = next;
                continue;
            }
            i += 1;
            continue;
        }
        if b[i..].starts_with(b"r#") && b.get(i + 2).is_some_and(|c| is_ident_start(*c)) {
            let start = i + 2;
            let mut end = start + 1;
            while end < b.len() && is_ident_continue(b[end]) {
                end += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Ident(src[start..end].to_owned()),
                line,
            });
            i = end;
            continue;
        }
        if is_ident_start(ch) {
            let start = i;
            i += 1;
            while i < b.len() && is_ident_continue(b[i]) {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Ident(src[start..i].to_owned()),
                line,
            });
            continue;
        }
        if let Some((kind, len)) = lex_punct(b, i) {
            tokens.push(Tok { kind, line });
            i += len;
            continue;
        }
        i += 1;
    }
    tokens
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_block_comment(b: &[u8], start: usize) -> (usize, usize) {
    let mut i = start + 2;
    let mut depth = 1usize;
    let mut lines = 0usize;
    while i < b.len() && depth > 0 {
        if b[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if b[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
        } else {
            if b[i] == b'\n' {
                lines += 1;
            }
            i += 1;
        }
    }
    (i, lines)
}

fn lex_raw_string(b: &[u8], start: usize) -> Option<(String, usize, usize)> {
    let prefix = if b[start] == b'r' {
        1
    } else if (b[start] == b'b' || b[start] == b'c') && b.get(start + 1) == Some(&b'r') {
        2
    } else {
        return None;
    };
    let mut k = start + prefix;
    let mut hashes = 0usize;
    while b.get(k) == Some(&b'#') {
        hashes += 1;
        k += 1;
    }
    if b.get(k) != Some(&b'"') {
        return None;
    }
    k += 1;
    let content_start = k;
    let mut lines = 0usize;
    while k < b.len() {
        if b[k] == b'\n' {
            lines += 1;
        }
        if b[k] == b'"' {
            let mut close = 0usize;
            while close < hashes && b.get(k + 1 + close) == Some(&b'#') {
                close += 1;
            }
            if close == hashes {
                let text = String::from_utf8_lossy(&b[content_start..k]).into_owned();
                return Some((text, k + 1 + hashes, lines));
            }
        }
        k += 1;
    }
    let text = String::from_utf8_lossy(&b[content_start..]).into_owned();
    Some((text, b.len(), lines))
}

fn lex_quoted_string(b: &[u8], start: usize) -> (String, usize, usize) {
    let mut i = start + 1;
    let mut out = Vec::new();
    let mut lines = 0usize;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            match b[i + 1] {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'\n' => lines += 1,
                other => out.push(other),
            }
            i += 2;
            continue;
        }
        if b[i] == b'"' {
            return (String::from_utf8_lossy(&out).into_owned(), i + 1, lines);
        }
        if b[i] == b'\n' {
            lines += 1;
        }
        out.push(b[i]);
        i += 1;
    }
    (String::from_utf8_lossy(&out).into_owned(), b.len(), lines)
}

fn skip_char_literal(b: &[u8], start: usize) -> Option<usize> {
    let mut k = start + 1;
    if b.get(k) == Some(&b'\\') {
        k += 2;
        while k < b.len() && b[k] != b'\'' && b[k] != b'\n' {
            k += 1;
        }
        return (b.get(k) == Some(&b'\'')).then_some(k + 1);
    }
    let first = *b.get(k)?;
    if first == b'\n' || first == b'\'' {
        return None;
    }
    let len = if first < 0x80 {
        1
    } else if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else {
        4
    };
    (b.get(k + len) == Some(&b'\'')).then_some(k + len + 1)
}

fn lex_punct(b: &[u8], i: usize) -> Option<(TokKind, usize)> {
    if b[i..].starts_with(b"::") {
        return Some((TokKind::ColonColon, 2));
    }
    if b[i..].starts_with(b"==") {
        return Some((TokKind::EqEq, 2));
    }
    if b[i..].starts_with(b"!=") {
        return Some((TokKind::NotEq, 2));
    }
    if b[i..].starts_with(b"=>") {
        return Some((TokKind::FatArrow, 2));
    }
    let c = b[i] as char;
    if matches!(
        c,
        '(' | ')'
            | '{'
            | '}'
            | '['
            | ']'
            | '='
            | ';'
            | ','
            | '.'
            | ':'
            | '!'
            | '|'
            | '&'
            | '*'
            | '<'
            | '>'
    ) {
        return Some((TokKind::Punct(c), 1));
    }
    None
}
