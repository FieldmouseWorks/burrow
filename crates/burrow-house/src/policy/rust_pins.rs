//! Rust constant, effort/model assignment, and CLI/env pin checks for
//! `burrow-house role-policy`, including lexical `let`/`const`/`static`
//! indirection resolution.

use std::sync::LazyLock;

use regex::Regex;

use super::rust::{
    enclosing_fn_has_role, enclosing_fn_name, find_fn_params, slice_contains_engine_fallback_value,
};
use super::rust_expr::{
    call_helper_matches, eval_structured, rhs_has_role_or_str_dispatch, strip_expr_wrappers,
    unwrap_from_call, unwrap_named_call,
};
use super::rust_lex::{Tok, TokKind, find_matching, find_top_level_punct};
use super::rust_role::is_direct_role_conditional;
use super::rust_str::eval_string_builder;
use crate::policy::{
    Finding, Kind, is_cli_usage_metavar, is_engine_placeholder, is_value_placeholder,
};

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
        let is_engine_name = id == "engine";
        if !is_effort_name && !is_model_name && !is_engine_name {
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
            } else if is_engine_name
                && !is_direct_role_conditional(rhs)
                && (enclosing_fn_has_role(tokens, i)
                    || rhs_has_role_or_str_dispatch(tokens, rhs_start, rhs, &mut Vec::new(), 0))
                && rhs_pins_engine(tokens, rhs_start, rhs, &mut visited, 0)
            {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::RoleEngineOverride,
                    detail: format!("`{id}` pinned to a hardcoded engine outside settings"),
                });
            }
        }

        if let Some((unwrap_line, args_start, args)) = trailing_unwrap_or(tokens, i + 1) {
            if is_display_dash_in_format_macro(tokens, i, args) {
                continue;
            }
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
    if rhs.is_empty() {
        return false;
    }
    if depth > 16 {
        return true;
    }
    let (rhs_start, rhs) = strip_expr_wrappers(rhs_start, rhs);
    if let Some(res) = eval_structured(tokens, rhs_start, rhs, visited, depth, rhs_pins_effort) {
        return res;
    }
    if rhs.len() == 1 && rhs[0].as_str().is_some_and(|s| !is_value_placeholder(s)) {
        return true;
    }
    if let Some((inner_start, inner)) = unwrap_named_call(rhs_start, rhs, &["Some"]) {
        return rhs_pins_effort(tokens, inner_start, inner, visited, depth + 1);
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
    if let Some((inner_start, inner)) = unwrap_from_call(rhs_start, rhs) {
        return rhs_pins_effort(tokens, inner_start, inner, visited, depth + 1);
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
    if eval_string_builder(
        tokens,
        rhs_start,
        rhs,
        visited,
        depth,
        rhs_pins_effort,
        |s| !is_value_placeholder(s),
    ) {
        return true;
    }
    call_helper_matches(tokens, rhs, visited, depth, rhs_pins_effort)
}

fn rhs_pins_some_model<'a>(
    tokens: &'a [Tok],
    rhs_start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if rhs.is_empty() {
        return false;
    }
    if depth > 16 {
        return true;
    }
    let (rhs_start, rhs) = strip_expr_wrappers(rhs_start, rhs);
    if let Some(res) = eval_structured(tokens, rhs_start, rhs, visited, depth, rhs_pins_some_model)
    {
        return res;
    }
    if let Some((inner_start, inner)) = unwrap_named_call(rhs_start, rhs, &["Some"]) {
        return rhs_pins_model(tokens, inner_start, inner, visited, depth + 1);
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
    call_helper_matches(tokens, rhs, visited, depth, rhs_pins_some_model)
}

fn rhs_pins_model<'a>(
    tokens: &'a [Tok],
    rhs_start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if rhs.is_empty() {
        return false;
    }
    if depth > 16 {
        return true;
    }
    let (rhs_start, rhs) = strip_expr_wrappers(rhs_start, rhs);
    if let Some(res) = eval_structured(tokens, rhs_start, rhs, visited, depth, rhs_pins_model) {
        return res;
    }
    if rhs.len() == 1 && rhs[0].as_str().is_some_and(|s| !is_value_placeholder(s)) {
        return true;
    }
    if let Some((inner_start, inner)) = unwrap_named_call(rhs_start, rhs, &["Some"]) {
        return rhs_pins_model(tokens, inner_start, inner, visited, depth + 1);
    }
    if let Some((inner_start, inner)) = unwrap_from_call(rhs_start, rhs) {
        return rhs_pins_model(tokens, inner_start, inner, visited, depth + 1);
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
    if eval_string_builder(
        tokens,
        rhs_start,
        rhs,
        visited,
        depth,
        rhs_pins_model,
        |s| !is_value_placeholder(s),
    ) {
        return true;
    }
    call_helper_matches(tokens, rhs, visited, depth, rhs_pins_model)
}

pub(crate) fn rhs_pins_engine<'a>(
    tokens: &'a [Tok],
    rhs_start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if rhs.is_empty() {
        return false;
    }
    if depth > 16 {
        return true;
    }
    let (rhs_start, rhs) = strip_expr_wrappers(rhs_start, rhs);
    if let Some(res) = eval_structured(tokens, rhs_start, rhs, visited, depth, rhs_pins_engine) {
        return res;
    }
    if rhs.len() == 1 && rhs[0].as_str().is_some_and(|s| !is_engine_placeholder(s)) {
        return true;
    }
    if rhs.len() >= 3
        && rhs[0].is_ident("Engine")
        && rhs[1].kind == TokKind::ColonColon
        && rhs[2]
            .as_ident()
            .is_some_and(|v| v.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
    {
        return true;
    }
    if let Some((inner_start, inner)) = unwrap_named_call(rhs_start, rhs, &["Some"]) {
        return rhs_pins_engine(tokens, inner_start, inner, visited, depth + 1);
    }
    if let Some((inner_start, inner)) = unwrap_from_call(rhs_start, rhs) {
        return rhs_pins_engine(tokens, inner_start, inner, visited, depth + 1);
    }
    if let Some(id) = single_ident_or_converted(rhs)
        && !visited.contains(&id)
        && let Some((b_start, bound)) = resolve_binding(tokens, rhs_start, id)
    {
        visited.push(id);
        let found = rhs_pins_engine(tokens, b_start, bound, visited, depth + 1);
        visited.pop();
        return found;
    }
    if eval_string_builder(
        tokens,
        rhs_start,
        rhs,
        visited,
        depth,
        rhs_pins_engine,
        |s| !is_engine_placeholder(s),
    ) {
        return true;
    }
    call_helper_matches(tokens, rhs, visited, depth, rhs_pins_engine)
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
        && rhs[i + 1].as_ident().is_some_and(|m| {
            matches!(
                m,
                "into" | "to_owned" | "to_string" | "clone" | "cloned" | "as_str" | "as_deref"
            )
        })
        && rhs[i + 2].is_punct('(')
        && rhs[i + 3].is_punct(')')
    {
        i += 4;
    }
    (i == rhs.len()).then_some(id)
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
        Regex::new(r"--model(?:=|\s+)([A-Za-z0-9._:@/-]+)").expect("model flag regex compiles")
    });

    for (i, tok) in tokens.iter().enumerate() {
        let Some(s) = tok.as_str() else {
            continue;
        };
        for cap in EFFORT_FLAG_RE.captures_iter(s) {
            let matched = cap.get(0).map_or("", |m| m.as_str());
            let usage_metavar = !matched.contains('=')
                && is_cli_usage_metavar(&cap[1])
                && is_usage_text_context(tokens, i, s);
            if !is_value_placeholder(&cap[1]) && !usage_metavar {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::HardcodedEffortPin,
                    detail: "hardcoded effort flag or config string in Rust code".into(),
                });
            }
        }
        for cap in MODEL_FLAG_RE.captures_iter(s) {
            let matched = cap.get(0).map_or("", |m| m.as_str());
            let usage_metavar = !matched.contains('=')
                && is_cli_usage_metavar(&cap[1])
                && is_usage_text_context(tokens, i, s);
            if !is_value_placeholder(&cap[1]) && !usage_metavar {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::HardcodedModelPin,
                    detail: "hardcoded `--model` flag value in Rust code".into(),
                });
            }
        }
        if s == "--effort" && next_arg_pins_value(tokens, i) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedEffortPin,
                detail: "hardcoded `--effort` argument literal in Rust code".into(),
            });
        }
        if s == "--model" && next_arg_pins_value(tokens, i) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedModelPin,
                detail: "hardcoded `--model` argument literal in Rust code".into(),
            });
        }
        if s == "CLAUDE_CODE_EFFORT_LEVEL" && next_arg_pins_value(tokens, i) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedEffortPin,
                detail: "hardcoded CLAUDE_CODE_EFFORT_LEVEL env value in Rust code".into(),
            });
        }
    }
}

fn next_arg_pins_value(tokens: &[Tok], flag_idx: usize) -> bool {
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
        return false;
    };
    let arg_slice = rhs_preview(&tokens[val_start..]);
    let mut visited = Vec::new();
    rhs_pins_model(tokens, val_start, arg_slice, &mut visited, 0)
}

fn is_display_dash_in_format_macro(tokens: &[Tok], pos: usize, args: &[Tok]) -> bool {
    if args.len() != 1 || args[0].as_str() != Some("-") {
        return false;
    }
    let mut depth = 0usize;
    let mut j = pos;
    while j > 0 {
        j -= 1;
        match tokens[j].kind {
            TokKind::Punct(')' | ']' | '}') => depth += 1,
            TokKind::Punct('(' | '[' | '{') => {
                if depth == 0 {
                    if j >= 2
                        && tokens[j - 1].is_punct('!')
                        && tokens[j - 2].as_ident().is_some_and(|m| {
                            matches!(
                                m,
                                "format"
                                    | "write"
                                    | "writeln"
                                    | "print"
                                    | "println"
                                    | "eprint"
                                    | "eprintln"
                            )
                        })
                    {
                        return true;
                    }
                    return false;
                }
                depth -= 1;
            }
            TokKind::Punct(';') if depth == 0 => return false,
            _ => {}
        }
    }
    false
}

fn is_usage_text_context(tokens: &[Tok], str_idx: usize, text: &str) -> bool {
    if is_inside_command_arg_call(tokens, str_idx) {
        return false;
    }
    let trimmed = text.trim_start();
    if trimmed.starts_with("Usage:") || trimmed.starts_with("usage:") {
        return true;
    }
    if enclosing_fn_name(tokens, str_idx).is_some_and(|n| {
        let lower = n.to_ascii_lowercase();
        lower.contains("help") || lower.contains("usage")
    }) {
        return true;
    }
    // Check if this string is the value of a `const`/`static` named `*USAGE*`/`*HELP*`.
    let mut j = str_idx;
    while j > 0 {
        j -= 1;
        if tokens[j].is_punct(';') || tokens[j].is_punct('{') || tokens[j].is_punct('}') {
            break;
        }
        if (tokens[j].is_ident("const") || tokens[j].is_ident("static"))
            && tokens.get(j + 1).and_then(Tok::as_ident).is_some_and(|n| {
                let upper = n.to_ascii_uppercase();
                upper.contains("USAGE") || upper.contains("HELP")
            })
        {
            return true;
        }
    }
    // Check if this string is a direct argument to an error/help constructor
    // (`Fail::new(...)`, `Err(...)`, `eprintln!(...)`, `println!(...)`).
    let mut depth = 0usize;
    let mut k = str_idx;
    while k > 0 {
        k -= 1;
        match tokens[k].kind {
            TokKind::Punct(')' | ']' | '}') => depth += 1,
            TokKind::Punct('(' | '[' | '{') => {
                if depth == 0 {
                    let is_err_or_help = (k >= 1 && tokens[k - 1].is_ident("Err"))
                        || (k >= 2
                            && tokens[k - 1].is_punct('!')
                            && tokens[k - 2]
                                .as_ident()
                                .is_some_and(|m| matches!(m, "eprintln" | "println")))
                        || (k >= 3
                            && tokens[k - 1].is_ident("new")
                            && tokens[k - 2].kind == TokKind::ColonColon
                            && tokens[k - 3].is_ident("Fail"));
                    return is_err_or_help;
                }
                depth -= 1;
            }
            TokKind::Punct(';') if depth == 0 => return false,
            _ => {}
        }
    }
    false
}

fn is_inside_command_arg_call(tokens: &[Tok], str_idx: usize) -> bool {
    let mut depth = 0usize;
    let mut k = str_idx;
    while k > 0 {
        k -= 1;
        match tokens[k].kind {
            TokKind::Punct(')' | ']' | '}') => depth += 1,
            TokKind::Punct('(' | '[' | '{') => {
                if depth == 0 {
                    return k >= 2
                        && tokens[k - 2].is_punct('.')
                        && tokens[k - 1]
                            .as_ident()
                            .is_some_and(|m| matches!(m, "arg" | "args" | "env"));
                }
                depth -= 1;
            }
            TokKind::Punct(';') if depth == 0 => return false,
            _ => {}
        }
    }
    false
}
