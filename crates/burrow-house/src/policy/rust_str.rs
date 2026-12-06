//! Static Rust string-builder evaluator (`concat!`, `format!`, `[...].concat()`,
//! `[...].join(...)`, and `.to_lowercase()`/`.trim()`/`.replace(...)` chains)
//! for `burrow-house role-policy`.

use super::rust_expr::{RhsPred, find_matching_back};
use super::rust_lex::{Tok, TokKind, find_matching};

/// Evaluate static Rust string-building expressions (`concat!`, `format!`,
/// `[...].concat()`, `[...].join(...)`, and string transform chains like
/// `.to_lowercase()`, `.trim()`, `.replace(...)`) without false-positiving on
/// dynamic config formatting or transforms.
pub(crate) fn eval_string_builder<'a>(
    tokens: &'a [Tok],
    start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
    pred: RhsPred,
    is_pinned_lit: fn(&str) -> bool,
) -> bool {
    if rhs.len() < 3 {
        return false;
    }
    if depth > 16 {
        return true;
    }
    if let Some((macro_name, args_start, args)) = unwrap_string_macro(start, rhs) {
        return eval_string_macro(
            macro_name,
            tokens,
            args_start,
            args,
            visited,
            depth,
            pred,
            is_pinned_lit,
        );
    }
    if rhs[0].is_punct('[')
        && let Some(close) = find_matching(rhs, 0, '[', ']')
        && rhs.get(close + 1).is_some_and(|t| t.is_punct('.'))
        && let Some(method) = rhs.get(close + 2).and_then(Tok::as_ident)
        && matches!(method, "concat" | "join")
        && rhs.get(close + 3).is_some_and(|t| t.is_punct('('))
        && find_matching(rhs, close + 3, '(', ')') == Some(rhs.len() - 1)
    {
        let sep = if method == "join" {
            rhs[close + 4..rhs.len() - 1]
                .first()
                .and_then(Tok::as_str)
                .unwrap_or("")
        } else {
            ""
        };
        return eval_slice_concat(
            tokens,
            start + 1,
            &rhs[1..close],
            sep,
            visited,
            depth,
            pred,
            is_pinned_lit,
        );
    }
    eval_string_transform(tokens, start, rhs, visited, depth, pred, is_pinned_lit)
}

fn unwrap_string_macro(start: usize, rhs: &[Tok]) -> Option<(&str, usize, &[Tok])> {
    if rhs.len() < 4 || !rhs[1].is_punct('!') {
        return None;
    }
    let name = rhs[0].as_ident()?;
    if !matches!(name, "concat" | "format") {
        return None;
    }
    let (open, close) = if rhs[2].is_punct('(') {
        ('(', ')')
    } else if rhs[2].is_punct('[') {
        ('[', ']')
    } else {
        return None;
    };
    if find_matching(rhs, 2, open, close) == Some(rhs.len() - 1) {
        return Some((name, start + 3, &rhs[3..rhs.len() - 1]));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn eval_string_macro<'a>(
    name: &str,
    tokens: &'a [Tok],
    args_start: usize,
    args: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
    pred: RhsPred,
    is_pinned_lit: fn(&str) -> bool,
) -> bool {
    let items = split_top_level_args(args_start, args);
    if items.is_empty() {
        return false;
    }
    if name == "concat" {
        let mut joined = String::new();
        for (_, item) in &items {
            if item.len() == 1
                && let Some(s) = item[0].as_str()
            {
                joined.push_str(s);
            }
        }
        if !joined.is_empty() && is_pinned_lit(&joined) {
            return true;
        }
        return items
            .into_iter()
            .any(|(s, sl)| pred(tokens, s, sl, visited, depth + 1));
    }
    let (_, first) = items[0];
    if first.len() == 1
        && let Some(fmt_str) = first[0].as_str()
    {
        let stripped = strip_format_placeholders(fmt_str);
        let cleaned = stripped.trim().trim_matches('-');
        if !cleaned.is_empty() && is_pinned_lit(cleaned) {
            return true;
        }
    }
    items
        .into_iter()
        .skip(1)
        .any(|(s, sl)| pred(tokens, s, sl, visited, depth + 1))
}

#[allow(clippy::too_many_arguments)]
fn eval_slice_concat<'a>(
    tokens: &'a [Tok],
    items_start: usize,
    inside: &'a [Tok],
    sep: &str,
    visited: &mut Vec<&'a str>,
    depth: usize,
    pred: RhsPred,
    is_pinned_lit: fn(&str) -> bool,
) -> bool {
    let items = split_top_level_args(items_start, inside);
    let mut joined = String::new();
    for (idx, (_, item)) in items.iter().enumerate() {
        if item.len() == 1
            && let Some(s) = item[0].as_str()
        {
            if idx > 0 && !joined.is_empty() {
                joined.push_str(sep);
            }
            joined.push_str(s);
        }
    }
    if !joined.is_empty() && is_pinned_lit(&joined) {
        return true;
    }
    items
        .into_iter()
        .any(|(s, sl)| pred(tokens, s, sl, visited, depth + 1))
}

fn eval_string_transform<'a>(
    tokens: &'a [Tok],
    start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
    pred: RhsPred,
    is_pinned_lit: fn(&str) -> bool,
) -> bool {
    if !rhs.last().is_some_and(|t| t.is_punct(')')) {
        return false;
    }
    let Some(open) = find_matching_back(rhs, rhs.len() - 1, '(', ')') else {
        return false;
    };
    if open < 2 || !rhs[open - 2].is_punct('.') {
        return false;
    }
    let Some(method) = rhs[open - 1].as_ident() else {
        return false;
    };
    let recv = &rhs[..open - 2];
    let call_args = &rhs[open + 1..rhs.len() - 1];
    if matches!(
        method,
        "to_lowercase"
            | "to_ascii_lowercase"
            | "to_uppercase"
            | "to_ascii_uppercase"
            | "trim"
            | "trim_start"
            | "trim_end"
    ) && call_args.is_empty()
    {
        if recv.len() == 1
            && let Some(s) = recv[0].as_str()
            && matches!(method, "to_lowercase" | "to_ascii_lowercase")
            && is_pinned_lit(&s.to_ascii_lowercase())
        {
            return true;
        }
        return pred(tokens, start, recv, visited, depth + 1);
    }
    if matches!(
        method,
        "replace" | "replacen" | "strip_prefix" | "strip_suffix"
    ) {
        if recv.len() == 1
            && let Some(s) = recv[0].as_str()
            && matches!(method, "replace" | "replacen")
        {
            let parts = split_top_level_args(start + open + 1, call_args);
            if parts.len() >= 2
                && let (Some(from), Some(to)) = (
                    parts[0].1.first().and_then(Tok::as_str),
                    parts[1].1.first().and_then(Tok::as_str),
                )
                && is_pinned_lit(&s.replace(from, to))
            {
                return true;
            }
        }
        return pred(tokens, start, recv, visited, depth + 1);
    }
    false
}

fn split_top_level_args(start: usize, tokens: &[Tok]) -> Vec<(usize, &[Tok])> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut seg_start = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => depth = depth.saturating_sub(1),
            TokKind::Punct(',') if depth == 0 => {
                if idx > seg_start {
                    out.push((start + seg_start, &tokens[seg_start..idx]));
                }
                seg_start = idx + 1;
            }
            _ => {}
        }
    }
    if seg_start < tokens.len() {
        out.push((start + seg_start, &tokens[seg_start..]));
    }
    out
}

fn strip_format_placeholders(fmt: &str) -> String {
    let mut out = String::with_capacity(fmt.len());
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            if chars.peek() == Some(&'{') {
                chars.next();
                out.push('{');
                continue;
            }
            for inner in chars.by_ref() {
                if inner == '}' {
                    break;
                }
            }
        } else if c == '}' && chars.peek() == Some(&'}') {
            chars.next();
            out.push('}');
        } else {
            out.push(c);
        }
    }
    out
}
