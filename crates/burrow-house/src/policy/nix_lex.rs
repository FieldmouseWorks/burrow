//! Lightweight line-numbered Nix lexer for `burrow-house role-policy`.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InterpPart {
    /// Static text fragment with its 1-based starting line number.
    Literal(usize, String),
    /// Tokenized `${ ... }` interpolation expression with its starting line.
    Expr(usize, Vec<Tok>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TokKind {
    Ident(String),
    Number(String),
    /// A plain non-interpolated string literal (`"high"` or `''high''`).
    Str(String),
    /// Ordered static text segments and tokenized `${ ... }` expressions of an
    /// interpolated Nix string.
    InterpStr(Vec<InterpPart>),
    /// Unquoted dynamic attribute interpolation (`${expr}` in attrpaths).
    DynAttr(Vec<Tok>),
    /// A Nix path literal (`./foo.nix`, `../lib/github-author.nix`, `/abs/path`).
    Path(String),
    /// Sentinel emitted when nested `${...}` interpolation depth exceeds the cap.
    DepthOverflow,
    Punct(char),
}

#[derive(Clone, Debug, PartialEq, Eq)]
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

    pub(crate) fn as_plain_str(&self) -> Option<&str> {
        match &self.kind {
            TokKind::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn is_punct(&self, c: char) -> bool {
        self.kind == TokKind::Punct(c)
    }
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

pub(crate) fn find_matching_let_in(tokens: &[Tok], start: usize) -> Option<usize> {
    let mut let_depth = 1usize;
    let mut brace_depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(start) {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => brace_depth += 1,
            TokKind::Punct(')' | '}' | ']') => brace_depth = brace_depth.saturating_sub(1),
            TokKind::Ident(ref id) if brace_depth == 0 && id == "let" => let_depth += 1,
            TokKind::Ident(ref id) if brace_depth == 0 && id == "in" => {
                let_depth -= 1;
                if let_depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn find_top_level_semi(tokens: &[Tok], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut let_depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(start) {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            TokKind::Ident(ref id) if depth == 0 && id == "let" => let_depth += 1,
            TokKind::Ident(ref id) if depth == 0 && id == "in" => {
                let_depth = let_depth.saturating_sub(1);
            }
            TokKind::Punct(';') if depth == 0 && let_depth == 0 => return Some(idx),
            _ => {}
        }
    }
    None
}

pub(crate) fn tokenize(src: &str) -> Vec<Tok> {
    tokenize_from(src, 1, 0)
}

fn tokenize_from(src: &str, start_line: usize, depth: usize) -> Vec<Tok> {
    if depth > 16 {
        return vec![Tok {
            kind: TokKind::DepthOverflow,
            line: start_line,
        }];
    }
    let b = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut line = start_line;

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
        if ch == b'#' {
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
        if b[i..].starts_with(b"''") {
            let (tok, next, added) = lex_indented_string(src, i, line, depth);
            tokens.push(tok);
            i = next;
            line += added;
            continue;
        }
        if ch == b'"' {
            let (tok, next, added) = lex_double_string(src, i, line, depth);
            tokens.push(tok);
            i = next;
            line += added;
            continue;
        }
        if b[i..].starts_with(b"${") {
            let (inner, next, added) = lex_antiquote(src, i + 2, line, depth);
            tokens.push(Tok {
                kind: TokKind::DynAttr(inner),
                line,
            });
            i = next;
            line += added;
            continue;
        }
        if is_nix_path_start(b, i) {
            let start = i;
            while i < b.len() && is_path_byte(b[i]) {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Path(src[start..i].to_owned()),
                line,
            });
            continue;
        }
        if ch.is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Number(src[start..i].to_owned()),
                line,
            });
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == b'_' {
            let start = i;
            i += 1;
            while i < b.len() && is_nix_ident_continue(b[i]) {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Ident(src[start..i].to_owned()),
                line,
            });
            continue;
        }
        if b[i..].starts_with(b"//") || b[i..].starts_with(b"==") || b[i..].starts_with(b"!=") {
            i += 2;
            continue;
        }
        let c = ch as char;
        if matches!(
            c,
            '{' | '}' | '[' | ']' | '(' | ')' | '=' | ';' | '.' | ':' | ',' | '@' | '+' | '?'
        ) {
            tokens.push(Tok {
                kind: TokKind::Punct(c),
                line,
            });
        }
        i += 1;
    }
    tokens
}

fn is_nix_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'\'')
}

fn is_path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+')
}

fn is_nix_path_start(b: &[u8], i: usize) -> bool {
    if b[i..].starts_with(b"./") || b[i..].starts_with(b"../") {
        return true;
    }
    b[i] == b'/'
        && b.get(i + 1)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

fn skip_block_comment(b: &[u8], start: usize) -> (usize, usize) {
    let mut i = start + 2;
    let mut lines = 0usize;
    while i < b.len() {
        if b[i..].starts_with(b"*/") {
            return (i + 2, lines);
        }
        if b[i] == b'\n' {
            lines += 1;
        }
        i += 1;
    }
    (b.len(), lines)
}

fn lex_double_string(
    src: &str,
    start: usize,
    start_line: usize,
    depth: usize,
) -> (Tok, usize, usize) {
    let b = src.as_bytes();
    let mut i = start + 1;
    let mut cur_line = start_line;
    let mut seg_line = start_line;
    let mut buf = Vec::new();
    let mut parts = Vec::new();
    let mut interpolated = false;

    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            match b[i + 1] {
                b'n' => buf.push(b'\n'),
                b't' => buf.push(b'\t'),
                b'r' => buf.push(b'\r'),
                b'"' => buf.push(b'"'),
                b'\\' => buf.push(b'\\'),
                b'$' => buf.push(b'$'),
                b'\n' => cur_line += 1,
                other => buf.push(other),
            }
            i += 2;
            continue;
        }
        if b[i..].starts_with(b"${") {
            interpolated = true;
            if !buf.is_empty() {
                parts.push(InterpPart::Literal(
                    seg_line,
                    String::from_utf8_lossy(&buf).into_owned(),
                ));
                buf.clear();
            }
            let expr_line = cur_line;
            let (inner, next, added) = lex_antiquote(src, i + 2, expr_line, depth);
            parts.push(InterpPart::Expr(expr_line, inner));
            i = next;
            cur_line += added;
            seg_line = cur_line;
            continue;
        }
        if b[i] == b'"' {
            i += 1;
            break;
        }
        if b[i] == b'\n' {
            cur_line += 1;
        }
        buf.push(b[i]);
        i += 1;
    }

    let tok = if interpolated {
        if !buf.is_empty() {
            parts.push(InterpPart::Literal(
                seg_line,
                String::from_utf8_lossy(&buf).into_owned(),
            ));
        }
        Tok {
            kind: TokKind::InterpStr(parts),
            line: start_line,
        }
    } else {
        Tok {
            kind: TokKind::Str(String::from_utf8_lossy(&buf).into_owned()),
            line: start_line,
        }
    };
    (tok, i, cur_line - start_line)
}

fn lex_indented_string(
    src: &str,
    start: usize,
    start_line: usize,
    depth: usize,
) -> (Tok, usize, usize) {
    let b = src.as_bytes();
    let mut i = start + 2;
    let mut cur_line = start_line;
    let mut seg_line = start_line;
    let mut buf = Vec::new();
    let mut parts = Vec::new();
    let mut interpolated = false;

    while i < b.len() {
        if b[i..].starts_with(b"'''") {
            buf.extend_from_slice(b"''");
            i += 3;
            continue;
        }
        if b[i..].starts_with(b"''$") {
            buf.push(b'$');
            i += 3;
            continue;
        }
        if b[i..].starts_with(b"''\\") && i + 3 < b.len() {
            if b[i + 3] == b'\n' {
                cur_line += 1;
            }
            buf.push(b[i + 3]);
            i += 4;
            continue;
        }
        if b[i..].starts_with(b"''") {
            i += 2;
            break;
        }
        if b[i..].starts_with(b"${") {
            interpolated = true;
            if !buf.is_empty() {
                parts.push(InterpPart::Literal(
                    seg_line,
                    String::from_utf8_lossy(&buf).into_owned(),
                ));
                buf.clear();
            }
            let expr_line = cur_line;
            let (inner, next, added) = lex_antiquote(src, i + 2, expr_line, depth);
            parts.push(InterpPart::Expr(expr_line, inner));
            i = next;
            cur_line += added;
            seg_line = cur_line;
            continue;
        }
        if b[i] == b'\n' {
            cur_line += 1;
        }
        buf.push(b[i]);
        i += 1;
    }

    let tok = if interpolated {
        if !buf.is_empty() {
            parts.push(InterpPart::Literal(
                seg_line,
                String::from_utf8_lossy(&buf).into_owned(),
            ));
        }
        Tok {
            kind: TokKind::InterpStr(parts),
            line: start_line,
        }
    } else {
        Tok {
            kind: TokKind::Str(String::from_utf8_lossy(&buf).into_owned()),
            line: start_line,
        }
    };
    (tok, i, cur_line - start_line)
}

fn lex_antiquote(
    src: &str,
    start: usize,
    start_line: usize,
    depth: usize,
) -> (Vec<Tok>, usize, usize) {
    let b = src.as_bytes();
    let mut i = start;
    let mut brace_depth = 1usize;
    let mut lines = 0usize;
    let mut expr_end = b.len();

    while i < b.len() && brace_depth > 0 {
        match b[i] {
            b'\n' => {
                lines += 1;
                i += 1;
            }
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b[i..].starts_with(b"/*") => {
                let (next, added) = skip_block_comment(b, i);
                i = next;
                lines += added;
            }
            b'"' => {
                let (_, next, added) = lex_double_string(src, i, 1, depth + 1);
                i = next;
                lines += added;
            }
            b'\'' if b[i..].starts_with(b"''") => {
                let (_, next, added) = lex_indented_string(src, i, 1, depth + 1);
                i = next;
                lines += added;
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth -= 1;
                if brace_depth == 0 {
                    expr_end = i;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    let inner = tokenize_from(&src[start..expr_end], start_line, depth + 1);
    (inner, i, lines)
}
