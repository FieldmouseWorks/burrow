//! Rust constant, effort/model assignment, and CLI/env pin checks for
//! `burrow-house role-policy`, including lexical `let`/`const`/`static`
//! indirection resolution.

use std::sync::LazyLock;

use regex::Regex;

use super::rust::{find_fn_params, slice_contains_engine_fallback_value};
use super::rust_lex::{Tok, TokKind, find_matching, find_top_level_punct};
use crate::policy::{Finding, Kind, is_value_placeholder};

/// Resolve a local `let`/`const`/`static` binding for `name` visible at
/// `use_idx`, returning its RHS slice (if not shadowed by a `fn` parameter).
pub(crate) fn resolve_binding<'a>(
    tokens: &'a [Tok],
    use_idx: usize,
    name: &str,
) -> Option<(usize, &'a [Tok])> {
    let target_scopes = enclosing_brace_scopes(tokens, use_idx);
    let mut latest: Option<(usize, &'a [Tok])> = None;
    let mut shadowed_by_param = false;
    let mut stack: Vec<usize> = Vec::new();
    let mut i = 0;

    while i < use_idx && i < tokens.len() {
        if tokens[i].is_punct('{') {
            stack.push(i);
            i += 1;
            continue;
        }
        if tokens[i].is_punct('}') {
            stack.pop();
            i += 1;
            continue;
        }
        let in_enclosing_scope = target_scopes.starts_with(&stack);
        if !in_enclosing_scope {
            i += 1;
            continue;
        }
        if tokens[i].is_ident("fn")
            && let Some((po, pc)) = find_fn_params(tokens, i + 1)
            && let Some(bo) = find_top_level_punct(tokens, pc + 1, '{', &[(';')])
            && target_scopes.contains(&bo)
            && params_bind_ident(&tokens[po + 1..pc], name)
        {
            latest = None;
            shadowed_by_param = true;
        } else if tokens[i].is_ident("let")
            && let Some((bound_name, rhs_start, semi)) = parse_let_binding(tokens, i)
            && bound_name == name
        {
            latest = Some((rhs_start, &tokens[rhs_start..semi]));
            shadowed_by_param = false;
        } else if (tokens[i].is_ident("const") || tokens[i].is_ident("static"))
            && let Some((bound_name, rhs_start, semi)) = parse_const_binding(tokens, i)
            && bound_name == name
        {
            latest = Some((rhs_start, &tokens[rhs_start..semi]));
            shadowed_by_param = false;
        }
        i += 1;
    }

    if latest.is_some() || shadowed_by_param {
        return latest;
    }

    // Rust `const`/`static` items declared later in the same module are in scope.
    let mut depth = 0usize;
    let mut j = use_idx;
    while j < tokens.len() {
        if tokens[j].is_punct('{') {
            depth += 1;
        } else if tokens[j].is_punct('}') {
            depth = depth.saturating_sub(1);
        } else if depth == 0
            && (tokens[j].is_ident("const") || tokens[j].is_ident("static"))
            && let Some((bound_name, rhs_start, semi)) = parse_const_binding(tokens, j)
            && bound_name == name
        {
            return Some((rhs_start, &tokens[rhs_start..semi]));
        }
        j += 1;
    }
    None
}

fn enclosing_brace_scopes(tokens: &[Tok], pos: usize) -> Vec<usize> {
    let mut stack = Vec::new();
    for (idx, tok) in tokens.iter().enumerate().take(pos) {
        if tok.is_punct('{') {
            stack.push(idx);
        } else if tok.is_punct('}') {
            stack.pop();
        }
    }
    stack
}

fn params_bind_ident(params: &[Tok], name: &str) -> bool {
    for (i, tok) in params.iter().enumerate() {
        if tok.is_ident(name) && params.get(i + 1).is_some_and(|t| t.is_punct(':')) {
            return true;
        }
    }
    false
}

fn parse_let_binding(tokens: &[Tok], start: usize) -> Option<(&str, usize, usize)> {
    let mut idx = start + 1;
    if tokens.get(idx).is_some_and(|t| t.is_ident("mut")) {
        idx += 1;
    }
    let name = tokens.get(idx)?.as_ident()?;
    let eq = find_top_level_punct(tokens, idx + 1, '=', &[(';'), ('{')])?;
    let semi = find_top_level_punct(tokens, eq + 1, ';', &[])?;
    Some((name, eq + 1, semi))
}

fn parse_const_binding(tokens: &[Tok], start: usize) -> Option<(&str, usize, usize)> {
    let name = tokens.get(start + 1)?.as_ident()?;
    let eq = find_top_level_punct(tokens, start + 2, '=', &[(';'), ('{')])?;
    let semi = find_top_level_punct(tokens, eq + 1, ';', &[])?;
    Some((name, eq + 1, semi))
}

pub(crate) fn check_constants(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
    for (i, tok) in tokens.iter().enumerate() {
        if !(tok.is_ident("const") || tok.is_ident("static")) {
            continue;
        }
        let Some((name, rhs_start, semi)) = parse_const_binding(tokens, i) else {
            continue;
        };
        let rhs = &tokens[rhs_start..semi];
        let mut visited = vec![name];
        if is_role_engine_const(name)
            && slice_contains_engine_fallback_value(tokens, rhs_start, rhs, true, &mut visited, 0)
        {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::FallbackEnginePin,
                detail: format!("constant `{name}` pins a role/fallback engine outside settings"),
            });
        } else if is_effort_const(name) && rhs_pins_effort(tokens, rhs_start, rhs, &mut visited, 0)
        {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedEffortPin,
                detail: format!("constant `{name}` pins an effort level outside settings"),
            });
        } else if is_model_const(name) && rhs_pins_model(tokens, rhs_start, rhs, &mut visited, 0) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedModelPin,
                detail: format!("constant `{name}` pins a model outside settings"),
            });
        }
    }
}

fn is_role_engine_const(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "JUDGE_",
        "PLANNER_",
        "REVIEW_",
        "REVIEWER_",
        "FIX_",
        "TRIAGE_",
        "STUCK_",
        "INBOX_",
        "UPDATE_",
        "BACKUP_",
        "FIRMWARE_",
        "STEWARD_",
        "ROLE_",
        "FALLBACK_",
    ];
    name.ends_with("_ENGINE") && PREFIXES.iter().any(|p| name.starts_with(p))
}

fn is_effort_const(name: &str) -> bool {
    name == "DEFAULT_EFFORT" || (name.ends_with("_EFFORT") && !name.ends_with("_EFFORTS"))
}

fn is_model_const(name: &str) -> bool {
    name == "DEFAULT_MODEL" || (name.ends_with("_MODEL") && !name.ends_with("_MODELS"))
}

pub(crate) fn check_effort_and_model_pins(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
    for (i, tok) in tokens.iter().enumerate() {
        let Some(id) = tok.as_ident() else {
            continue;
        };
        let is_effort_name = matches!(
            id,
            "effort"
                | "default_effort"
                | "effort_level"
                | "reasoning_effort"
                | "model_reasoning_effort"
        );
        let is_model_name = matches!(id, "model" | "default_model");
        if !is_effort_name && !is_model_name {
            continue;
        }

        if let Some(op) = tokens.get(i + 1)
            && (op.is_punct('=') || op.is_punct(':'))
        {
            let rhs_start = i + 2;
            let rhs = rhs_preview(&tokens[rhs_start..]);
            let mut visited = Vec::new();
            if is_effort_name && rhs_pins_effort(tokens, rhs_start, rhs, &mut visited, 0) {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::HardcodedEffortPin,
                    detail: format!("`{id}` pinned to a hardcoded effort level outside settings"),
                });
            } else if is_model_name
                && ((id == "default_model"
                    && rhs_pins_model(tokens, rhs_start, rhs, &mut visited, 0))
                    || (id == "model"
                        && rhs_pins_some_model(tokens, rhs_start, rhs, &mut visited, 0)))
            {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::HardcodedModelPin,
                    detail: format!("`{id}` pinned to a hardcoded model string outside settings"),
                });
            }
        }

        if let Some((unwrap_line, args_start, args)) = trailing_unwrap_or(tokens, i + 1) {
            let mut visited = Vec::new();
            if is_effort_name && rhs_pins_effort(tokens, args_start, args, &mut visited, 0) {
                out.push(Finding {
                    path: path.to_owned(),
                    line: unwrap_line,
                    kind: Kind::HardcodedEffortPin,
                    detail: format!("`{id}` falls back to a hardcoded effort level"),
                });
            } else if is_model_name && rhs_pins_model(tokens, args_start, args, &mut visited, 0) {
                out.push(Finding {
                    path: path.to_owned(),
                    line: unwrap_line,
                    kind: Kind::HardcodedModelPin,
                    detail: format!("`{id}` falls back to a hardcoded model string"),
                });
            }
        }
    }
}

fn rhs_preview(slice: &[Tok]) -> &[Tok] {
    let mut depth = 0usize;
    for (idx, tok) in slice.iter().enumerate() {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => {
                if depth == 0 {
                    return &slice[..idx];
                }
                depth -= 1;
            }
            TokKind::Punct(';' | ',') if depth == 0 => return &slice[..idx],
            _ => {}
        }
    }
    slice
}

fn rhs_pins_effort<'a>(
    tokens: &'a [Tok],
    rhs_start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if depth > 8 || rhs.is_empty() {
        return false;
    }
    let (rhs_start, rhs) = unwrap_closure(rhs_start, rhs);
    if rhs.first().is_some_and(|t| t.is_ident("if")) {
        return if_branches_match(tokens, rhs_start, rhs, visited, depth, rhs_pins_effort);
    }
    if rhs
        .first()
        .and_then(Tok::as_str)
        .is_some_and(|s| !is_value_placeholder(s))
    {
        return true;
    }
    if rhs.len() >= 3
        && rhs[0].is_ident("Some")
        && rhs[1].is_punct('(')
        && let Some(end) = find_matching(rhs, 1, '(', ')')
    {
        return rhs_pins_effort(tokens, rhs_start + 2, &rhs[2..end], visited, depth + 1);
    }
    if rhs.len() >= 3
        && rhs[0].is_ident("Effort")
        && rhs[1].kind == TokKind::ColonColon
        && rhs[2]
            .as_ident()
            .is_some_and(|v| v.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
    {
        return true;
    }
    if rhs.len() >= 5
        && rhs[0].is_ident("String")
        && rhs[1].kind == TokKind::ColonColon
        && rhs[2].is_ident("from")
        && rhs[3].is_punct('(')
        && let Some(end) = find_matching(rhs, 3, '(', ')')
    {
        return rhs_pins_effort(tokens, rhs_start + 4, &rhs[4..end], visited, depth + 1);
    }
    if let Some(id) = single_ident_or_converted(rhs)
        && !visited.contains(&id)
        && let Some((b_start, bound)) = resolve_binding(tokens, rhs_start, id)
    {
        visited.push(id);
        let found = rhs_pins_effort(tokens, b_start, bound, visited, depth + 1);
        visited.pop();
        return found;
    }
    false
}

fn rhs_pins_some_model<'a>(
    tokens: &'a [Tok],
    rhs_start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if depth > 8 || rhs.is_empty() {
        return false;
    }
    let (rhs_start, rhs) = unwrap_closure(rhs_start, rhs);
    if rhs.first().is_some_and(|t| t.is_ident("if")) {
        return if_branches_match(tokens, rhs_start, rhs, visited, depth, rhs_pins_some_model);
    }
    if rhs.len() >= 3
        && rhs[0].is_ident("Some")
        && rhs[1].is_punct('(')
        && let Some(end) = find_matching(rhs, 1, '(', ')')
    {
        return rhs_pins_model(tokens, rhs_start + 2, &rhs[2..end], visited, depth + 1);
    }
    if let Some(id) = single_ident_or_converted(rhs)
        && !visited.contains(&id)
        && let Some((b_start, bound)) = resolve_binding(tokens, rhs_start, id)
    {
        visited.push(id);
        let found = rhs_pins_some_model(tokens, b_start, bound, visited, depth + 1);
        visited.pop();
        return found;
    }
    false
}

fn rhs_pins_model<'a>(
    tokens: &'a [Tok],
    rhs_start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if depth > 8 || rhs.is_empty() {
        return false;
    }
    let (rhs_start, rhs) = unwrap_closure(rhs_start, rhs);
    if rhs.first().is_some_and(|t| t.is_ident("if")) {
        return if_branches_match(tokens, rhs_start, rhs, visited, depth, rhs_pins_model);
    }
    if rhs
        .first()
        .and_then(Tok::as_str)
        .is_some_and(|s| !is_value_placeholder(s))
    {
        return true;
    }
    if rhs.len() >= 3
        && rhs[0].is_ident("Some")
        && rhs[1].is_punct('(')
        && let Some(end) = find_matching(rhs, 1, '(', ')')
    {
        return rhs_pins_model(tokens, rhs_start + 2, &rhs[2..end], visited, depth + 1);
    }
    if rhs.len() >= 5
        && rhs[0].is_ident("String")
        && rhs[1].kind == TokKind::ColonColon
        && rhs[2].is_ident("from")
        && rhs[3].is_punct('(')
        && let Some(end) = find_matching(rhs, 3, '(', ')')
    {
        return rhs_pins_model(tokens, rhs_start + 4, &rhs[4..end], visited, depth + 1);
    }
    if let Some(id) = single_ident_or_converted(rhs)
        && !visited.contains(&id)
        && let Some((b_start, bound)) = resolve_binding(tokens, rhs_start, id)
    {
        visited.push(id);
        let found = rhs_pins_model(tokens, b_start, bound, visited, depth + 1);
        visited.pop();
        return found;
    }
    false
}

pub(crate) fn single_ident_or_converted(rhs: &[Tok]) -> Option<&str> {
    let mut start = 0;
    while start < rhs.len() && (rhs[start].is_punct('&') || rhs[start].is_punct('*')) {
        start += 1;
    }
    let id = rhs.get(start)?.as_ident()?;
    if matches!(id, "None" | "Some" | "true" | "false" | "self" | "Self") {
        return None;
    }
    let mut i = start + 1;
    while i + 3 < rhs.len()
        && rhs[i].is_punct('.')
        && rhs[i + 1]
            .as_ident()
            .is_some_and(|m| matches!(m, "into" | "to_owned" | "to_string" | "clone" | "as_str"))
        && rhs[i + 2].is_punct('(')
        && rhs[i + 3].is_punct(')')
    {
        i += 4;
    }
    (i == rhs.len()).then_some(id)
}

type RhsPred = for<'a> fn(&'a [Tok], usize, &'a [Tok], &mut Vec<&'a str>, usize) -> bool;

fn if_branches_match<'a>(
    tokens: &'a [Tok],
    rhs_start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
    pred: RhsPred,
) -> bool {
    let Some(open) = find_top_level_punct(rhs, 1, '{', &[(';')]) else {
        return false;
    };
    let Some(close) = find_matching(rhs, open, '{', '}') else {
        return false;
    };
    if pred(
        tokens,
        rhs_start + open + 1,
        &rhs[open + 1..close],
        visited,
        depth + 1,
    ) {
        return true;
    }
    let after = close + 1;
    if rhs.get(after).is_some_and(|t| t.is_ident("else")) {
        if rhs.get(after + 1).is_some_and(|t| t.is_ident("if")) {
            return if_branches_match(
                tokens,
                rhs_start + after + 1,
                &rhs[after + 1..],
                visited,
                depth + 1,
                pred,
            );
        }
        if rhs.get(after + 1).is_some_and(|t| t.is_punct('{'))
            && let Some(else_close) = find_matching(rhs, after + 1, '{', '}')
        {
            return pred(
                tokens,
                rhs_start + after + 2,
                &rhs[after + 2..else_close],
                visited,
                depth + 1,
            );
        }
    }
    false
}

fn unwrap_closure(rhs_start: usize, rhs: &[Tok]) -> (usize, &[Tok]) {
    if rhs.len() >= 2 && rhs[0].is_punct('|') && rhs[1].is_punct('|') {
        (rhs_start + 2, &rhs[2..])
    } else {
        (rhs_start, rhs)
    }
}

fn trailing_unwrap_or(tokens: &[Tok], mut idx: usize) -> Option<(usize, usize, &[Tok])> {
    while idx + 3 < tokens.len()
        && tokens[idx].is_punct('.')
        && tokens[idx + 1]
            .as_ident()
            .is_some_and(|m| matches!(m, "as_deref" | "as_ref" | "clone"))
        && tokens[idx + 2].is_punct('(')
        && tokens[idx + 3].is_punct(')')
    {
        idx += 4;
    }
    if tokens.get(idx).is_some_and(|t| t.is_punct('.'))
        && tokens
            .get(idx + 1)
            .and_then(Tok::as_ident)
            .is_some_and(|m| matches!(m, "unwrap_or" | "unwrap_or_else"))
        && tokens.get(idx + 2).is_some_and(|t| t.is_punct('('))
        && let Some(end) = find_matching(tokens, idx + 2, '(', ')')
    {
        return Some((tokens[idx + 1].line, idx + 3, &tokens[idx + 3..end]));
    }
    None
}

pub(crate) fn check_cli_and_env_pins(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
    static EFFORT_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:--effort(?:=|\s+)|",
            r"model_reasoning_effort\s*=\s*\x22?|",
            r"CLAUDE_CODE_EFFORT_LEVEL\s*=\s*\x22?)",
            r"([A-Za-z0-9._:@/-]+)",
        ))
        .expect("effort flag regex compiles")
    });
    static MODEL_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"--model=([A-Za-z0-9._:@/-]+)").expect("model flag regex compiles")
    });

    for (i, tok) in tokens.iter().enumerate() {
        let Some(s) = tok.as_str() else {
            continue;
        };
        for cap in EFFORT_FLAG_RE.captures_iter(s) {
            if !is_value_placeholder(&cap[1]) {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::HardcodedEffortPin,
                    detail: "hardcoded effort flag or config string in Rust code".into(),
                });
            }
        }
        if let Some(cap) = MODEL_FLAG_RE.captures(s)
            && !is_value_placeholder(&cap[1])
        {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedModelPin,
                detail: "hardcoded --model flag value in Rust code".into(),
            });
        }
        if s == "--effort" && next_arg_literal(tokens, i).is_some_and(|v| !is_value_placeholder(v))
        {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedEffortPin,
                detail: "hardcoded `--effort` argument literal in Rust code".into(),
            });
        }
        if s == "--model" && next_arg_literal(tokens, i).is_some_and(|v| !is_value_placeholder(v)) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedModelPin,
                detail: "hardcoded `--model` argument literal in Rust code".into(),
            });
        }
        if s == "CLAUDE_CODE_EFFORT_LEVEL"
            && next_arg_literal(tokens, i).is_some_and(|v| !is_value_placeholder(v))
        {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedEffortPin,
                detail: "hardcoded CLAUDE_CODE_EFFORT_LEVEL env value in Rust code".into(),
            });
        }
    }
}

fn next_arg_literal(tokens: &[Tok], flag_idx: usize) -> Option<&str> {
    let mut after = flag_idx + 1;
    while after + 3 < tokens.len()
        && tokens[after].is_punct('.')
        && tokens[after + 1]
            .as_ident()
            .is_some_and(|m| matches!(m, "into" | "to_owned" | "to_string"))
        && tokens[after + 2].is_punct('(')
        && tokens[after + 3].is_punct(')')
    {
        after += 4;
    }
    let val_start = if tokens.get(after).is_some_and(|t| t.is_punct(',')) {
        after + 1
    } else if tokens.get(after).is_some_and(|t| t.is_punct(')'))
        && tokens.get(after + 1).is_some_and(|t| t.is_punct('.'))
        && tokens.get(after + 2).is_some_and(|t| t.is_ident("arg"))
        && tokens.get(after + 3).is_some_and(|t| t.is_punct('('))
    {
        after + 4
    } else {
        return None;
    };
    let arg_slice = rhs_preview(&tokens[val_start..]);
    let mut visited = Vec::new();
    resolve_str_arg(tokens, val_start, arg_slice, &mut visited, 0)
}

fn resolve_str_arg<'a>(
    tokens: &'a [Tok],
    start: usize,
    slice: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> Option<&'a str> {
    if depth > 8 || slice.is_empty() {
        return None;
    }
    if let Some(val) = slice.first().and_then(Tok::as_str) {
        return Some(val);
    }
    if slice.len() >= 5
        && slice[0]
            .as_ident()
            .is_some_and(|id| matches!(id, "String" | "OsString"))
        && slice[1].kind == TokKind::ColonColon
        && slice[2].is_ident("from")
        && slice[3].is_punct('(')
        && let Some(end) = find_matching(slice, 3, '(', ')')
    {
        return resolve_str_arg(tokens, start + 4, &slice[4..end], visited, depth + 1);
    }
    if let Some(id) = single_ident_or_converted(slice)
        && !visited.contains(&id)
        && let Some((b_start, bound)) = resolve_binding(tokens, start, id)
    {
        visited.push(id);
        let found = resolve_str_arg(tokens, b_start, bound, visited, depth + 1);
        visited.pop();
        return found;
    }
    None
}
