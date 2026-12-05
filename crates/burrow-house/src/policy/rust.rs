//! Rust source analyzer for `burrow-house role-policy`.
//!
//! Strips inline `#[cfg(test)]` blocks before tokenizing so test fixtures
//! never trigger false positives, while keeping exact 1-based line numbers.

use std::sync::LazyLock;

use regex::Regex;

use super::rust_lex::{Tok, TokKind, find_matching, find_top_level_punct, tokenize};
use crate::policy::{
    Finding, Kind, contains_model_id, is_effort_literal, is_engine_name_literal,
    is_engine_placeholder, is_model_placeholder, is_settings_schema,
};
use crate::rust_cfg_test::strip_cfg_test;

pub(crate) fn check_source(path: &str, content: &str) -> Vec<Finding> {
    let prod = strip_cfg_test(content);
    let tokens = tokenize(&prod);
    let mut findings = Vec::new();
    let schema = is_settings_schema(path);

    check_model_ids(path, &tokens, &mut findings);
    check_role_conditionals(path, &tokens, &mut findings);
    if !schema {
        check_engine_fallbacks(path, &tokens, &mut findings);
        check_constants(path, &tokens, &mut findings);
        check_effort_and_model_pins(path, &tokens, &mut findings);
        check_cli_and_env_pins(path, &tokens, &mut findings);
    }
    findings
}

fn check_model_ids(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
    for tok in tokens {
        if let Some(s) = tok.as_str()
            && contains_model_id(s)
        {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedModelId,
                detail: "hardcoded model identifier in non-test Rust string literal".into(),
            });
        }
    }
}

fn check_role_conditionals(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_ident("if") {
            check_if_role(path, tokens, i, out);
        } else if tokens[i].is_ident("match") {
            check_match_role(path, tokens, i, out);
        }
        i += 1;
    }
}

fn check_if_role(path: &str, tokens: &[Tok], start: usize, out: &mut Vec<Finding>) {
    let Some(open_brace) = find_top_level_punct(tokens, start + 1, '{', &[(';')]) else {
        return;
    };
    let cond = &tokens[start + 1..open_brace];
    if !condition_matches_role_literal(cond) {
        return;
    }
    let Some(close_brace) = find_matching(tokens, open_brace, '{', '}') else {
        return;
    };
    let body = &tokens[open_brace + 1..close_brace];
    let else_body = find_else_block(tokens, close_brace + 1);
    let line = tokens[start].line;

    if slice_references_model_or_effort_policy(cond)
        || slice_references_model_or_effort_policy(body)
        || else_body.is_some_and(slice_references_model_or_effort_policy)
    {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::RoleModelOrEffortRule,
            detail:
                "role-conditional model or effort rule pinned in code; configure via live role settings"
                    .into(),
        });
        return;
    }
    let engine_ctx = assigned_to_engine(tokens, start)
        || enclosing_fn_name(tokens, start).is_some_and(is_engine_routing_fn);
    if block_selects_engine(body, engine_ctx)
        || else_body.is_some_and(|b| block_selects_engine(b, engine_ctx))
    {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::RoleEngineOverride,
            detail: "role-conditional engine override pinned in code; route via live role settings"
                .into(),
        });
    }
}

fn check_match_role(path: &str, tokens: &[Tok], start: usize, out: &mut Vec<Finding>) {
    let Some(open_brace) = find_top_level_punct(tokens, start + 1, '{', &[(';')]) else {
        return;
    };
    let scrutinee = &tokens[start + 1..open_brace];
    if !is_role_scrutinee(scrutinee) {
        return;
    }
    let Some(close_brace) = find_matching(tokens, open_brace, '{', '}') else {
        return;
    };
    let body = &tokens[open_brace + 1..close_brace];
    if !match_arms_have_string_pattern(body) {
        return;
    }
    let line = tokens[start].line;
    let engine_ctx = assigned_to_engine(tokens, start)
        || enclosing_fn_name(tokens, start).is_some_and(is_engine_routing_fn);
    if slice_references_model_or_effort_policy(body) || match_arms_return_effort_literal(body) {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::RoleModelOrEffortRule,
            detail:
                "match on role pins model or effort policy in code; configure via live role settings"
                    .into(),
        });
    } else if block_selects_engine(body, engine_ctx) {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::RoleEngineOverride,
            detail: "match on role pins engine policy in code; route via live role settings".into(),
        });
    }
}

fn find_else_block(tokens: &[Tok], mut idx: usize) -> Option<&[Tok]> {
    if !tokens.get(idx).is_some_and(|t| t.is_ident("else")) {
        return None;
    }
    idx += 1;
    if !tokens.get(idx).is_some_and(|t| t.is_punct('{')) {
        return None;
    }
    let close = find_matching(tokens, idx, '{', '}')?;
    Some(&tokens[idx + 1..close])
}

fn is_role_ident(name: &str) -> bool {
    matches!(name, "role" | "role_name" | "role_key")
}

fn is_role_scrutinee(tokens: &[Tok]) -> bool {
    tokens
        .iter()
        .any(|t| t.as_ident().is_some_and(is_role_ident))
        && !tokens
            .iter()
            .any(|t| t.is_ident("engine") || t.is_ident("model") || t.is_ident("effort"))
}

fn condition_matches_role_literal(cond: &[Tok]) -> bool {
    if !cond.iter().any(|t| t.as_ident().is_some_and(is_role_ident)) {
        return false;
    }
    for (i, tok) in cond.iter().enumerate() {
        if matches!(tok.kind, TokKind::EqEq | TokKind::NotEq) {
            let lhs = &cond[..i];
            let rhs = &cond[i + 1..];
            if (ends_with_role_expr(lhs) && starts_with_str_or_some_str(rhs))
                || (ends_with_str_or_some_str(lhs) && starts_with_role_expr(rhs))
            {
                return true;
            }
        }
        if tok.is_ident("matches")
            && cond.get(i + 1).is_some_and(|t| t.is_punct('!'))
            && cond.get(i + 2).is_some_and(|t| t.is_punct('('))
            && let Some(end) = find_matching(cond, i + 2, '(', ')')
        {
            let inner = &cond[i + 3..end];
            if inner
                .iter()
                .any(|t| t.as_ident().is_some_and(is_role_ident))
                && inner.iter().any(|t| t.as_str().is_some())
            {
                return true;
            }
        }
        if tok.as_ident().is_some_and(|id| {
            matches!(
                id,
                "starts_with" | "ends_with" | "eq_ignore_ascii_case" | "contains"
            )
        }) && i >= 2
            && cond[i - 1].is_punct('.')
            && ends_with_role_expr(&cond[..i - 1])
            && cond.get(i + 1).is_some_and(|t| t.is_punct('('))
            && let Some(end) = find_matching(cond, i + 1, '(', ')')
            && cond[i + 2..end].iter().any(|t| t.as_str().is_some())
        {
            return true;
        }
        if tok.is_punct('=')
            && !matches!(
                cond.get(i.saturating_sub(1)).map(|t| &t.kind),
                Some(TokKind::Punct('=' | '!' | '<' | '>'))
            )
            && cond[..i].iter().any(|t| t.is_ident("let"))
            && cond[..i].iter().any(|t| t.as_str().is_some())
            && starts_with_role_expr(&cond[i + 1..])
        {
            return true;
        }
    }
    false
}

fn ends_with_role_expr(slice: &[Tok]) -> bool {
    let mut end = slice.len();
    while end >= 4
        && slice[end - 1].is_punct(')')
        && slice[end - 2].is_punct('(')
        && slice[end - 3]
            .as_ident()
            .is_some_and(|m| matches!(m, "as_deref" | "as_str"))
        && slice[end - 4].is_punct('.')
    {
        end -= 4;
    }
    end > 0 && slice[end - 1].as_ident().is_some_and(is_role_ident)
}

fn starts_with_role_expr(slice: &[Tok]) -> bool {
    let mut idx = 0;
    while idx < slice.len() && (slice[idx].is_punct('&') || slice[idx].is_punct('*')) {
        idx += 1;
    }
    if slice
        .get(idx)
        .and_then(Tok::as_ident)
        .is_some_and(is_role_ident)
    {
        return true;
    }
    for k in idx..slice.len().min(idx + 5) {
        if slice[k].is_punct('.')
            && slice
                .get(k + 1)
                .and_then(Tok::as_ident)
                .is_some_and(is_role_ident)
        {
            return true;
        }
    }
    false
}

fn starts_with_str_or_some_str(slice: &[Tok]) -> bool {
    if slice.first().and_then(Tok::as_str).is_some() {
        return true;
    }
    slice.len() >= 4
        && slice[0].is_ident("Some")
        && slice[1].is_punct('(')
        && slice[2].as_str().is_some()
}

fn ends_with_str_or_some_str(slice: &[Tok]) -> bool {
    if slice.last().and_then(Tok::as_str).is_some() {
        return true;
    }
    slice.len() >= 4
        && slice[slice.len() - 1].is_punct(')')
        && slice[slice.len() - 2].as_str().is_some()
        && slice[slice.len() - 3].is_punct('(')
        && slice[slice.len() - 4].is_ident("Some")
}

fn slice_references_model_or_effort_policy(slice: &[Tok]) -> bool {
    for (i, tok) in slice.iter().enumerate() {
        if let Some(id) = tok.as_ident()
            && matches!(
                id,
                "model" | "effort" | "default_model" | "default_effort" | "effort_level" | "Effort"
            )
        {
            let prev_dot = i > 0 && slice[i - 1].is_punct('.');
            let next_op = slice.get(i + 1).is_some_and(|t| {
                matches!(
                    t.kind,
                    TokKind::Punct('.' | '=' | ':') | TokKind::EqEq | TokKind::NotEq
                ) || t.kind == TokKind::ColonColon
            });
            if prev_dot || next_op {
                return true;
            }
        }
        if let Some(s) = tok.as_str() {
            let lower = s.to_ascii_lowercase();
            if (lower.contains("model") || lower.contains("effort"))
                && (lower.contains("requires")
                    || lower.contains("must ")
                    || lower.contains("default")
                    || lower.contains("explicit"))
            {
                return true;
            }
        }
    }
    false
}

fn block_selects_engine(slice: &[Tok], engine_context: bool) -> bool {
    for (i, tok) in slice.iter().enumerate() {
        if tok.is_ident("Engine")
            && slice
                .get(i + 1)
                .is_some_and(|t| t.kind == TokKind::ColonColon)
        {
            return true;
        }
        if tok.is_ident("engine") && slice.get(i + 1).is_some_and(|t| t.is_punct('=')) {
            return true;
        }
        if engine_context
            && let Some(s) = tok.as_str()
            && is_engine_name_literal(s)
            && !is_effort_literal(s)
        {
            return true;
        }
    }
    false
}

fn is_engine_routing_fn(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("engine")
        || lower.contains("route")
        || lower.contains("resolve")
        || lower.contains("choice")
        || lower.contains("pick")
        || lower.contains("select")
}

fn assigned_to_engine(tokens: &[Tok], expr_start: usize) -> bool {
    let Some(eq) = expr_start.checked_sub(1) else {
        return false;
    };
    if !tokens[eq].is_punct('=') {
        return false;
    }
    let start = eq.saturating_sub(6);
    tokens[start..eq]
        .iter()
        .rev()
        .take_while(|t| !t.is_punct(';') && !t.is_punct('{') && !t.is_punct('}'))
        .any(|t| {
            t.as_ident()
                .is_some_and(|id| id.to_ascii_lowercase().contains("engine"))
        })
}

fn enclosing_fn_name(tokens: &[Tok], pos: usize) -> Option<&str> {
    let mut found = None;
    let mut i = 0;
    while i < pos {
        if tokens[i].is_ident("fn")
            && let Some(name) = tokens.get(i + 1).and_then(Tok::as_ident)
            && let Some((_, params_close)) = find_fn_params(tokens, i + 1)
            && let Some(body_open) = find_top_level_punct(tokens, params_close + 1, '{', &[(';')])
            && let Some(body_close) = find_matching(tokens, body_open, '{', '}')
            && body_open < pos
            && pos < body_close
        {
            found = Some(name);
        }
        i += 1;
    }
    found
}

fn match_arms_have_string_pattern(body: &[Tok]) -> bool {
    let mut depth = 0usize;
    let mut saw_str = false;
    for tok in body {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => depth = depth.saturating_sub(1),
            TokKind::Str(_) if depth == 0 => saw_str = true,
            TokKind::FatArrow if depth == 0 => {
                if saw_str {
                    return true;
                }
            }
            TokKind::Punct(',' | ';') if depth == 0 => saw_str = false,
            _ => {}
        }
    }
    false
}

fn match_arms_return_effort_literal(body: &[Tok]) -> bool {
    for (i, tok) in body.iter().enumerate() {
        if tok.kind == TokKind::FatArrow {
            let rhs = &body[i + 1..];
            if rhs
                .first()
                .and_then(Tok::as_str)
                .is_some_and(is_effort_literal)
                || (rhs.len() >= 3
                    && rhs[0].is_ident("Some")
                    && rhs[1].is_punct('(')
                    && rhs[2].as_str().is_some_and(is_effort_literal))
            {
                return true;
            }
        }
    }
    false
}

fn check_engine_fallbacks(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
    for (i, tok) in tokens.iter().enumerate() {
        if tok.is_ident("engine_default")
            && tokens.get(i + 1).is_some_and(|t| t.is_punct('('))
            && let Some(end) = find_matching(tokens, i + 1, '(', ')')
        {
            let fallback_arg = last_top_level_arg(&tokens[i + 2..end]);
            if slice_contains_engine_fallback_value(fallback_arg, true) {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::FallbackEnginePin,
                    detail: "engine_default called with hardcoded fallback engine; read default from settings schema".into(),
                });
            }
        }
    }

    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_ident("fn")
            && let Some(fn_name) = tokens.get(i + 1).and_then(Tok::as_ident)
            && let Some((params_open, params_close)) = find_fn_params(tokens, i + 1)
        {
            let params = &tokens[params_open + 1..params_close];
            if params_have_role(params)
                && let Some(body_open) =
                    find_top_level_punct(tokens, params_close + 1, '{', &[(';')])
                && let Some(body_close) = find_matching(tokens, body_open, '{', '}')
            {
                check_role_fn_fallbacks(path, fn_name, &tokens[body_open + 1..body_close], out);
            }
        }
        i += 1;
    }
}

fn last_top_level_arg(mut args: &[Tok]) -> &[Tok] {
    while args.last().is_some_and(|t| t.is_punct(',')) {
        args = &args[..args.len() - 1];
    }
    let mut depth = 0usize;
    let mut last_comma = None;
    for (idx, tok) in args.iter().enumerate() {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => depth = depth.saturating_sub(1),
            TokKind::Punct(',') if depth == 0 => last_comma = Some(idx),
            _ => {}
        }
    }
    match last_comma {
        Some(pos) => &args[pos + 1..],
        None => args,
    }
}

fn find_fn_params(tokens: &[Tok], start: usize) -> Option<(usize, usize)> {
    let mut i = start;
    tokens.get(i)?.as_ident()?;
    i += 1;
    if tokens.get(i).is_some_and(|t| t.is_punct('<')) {
        let mut depth = 0usize;
        while i < tokens.len() {
            if tokens[i].is_punct('<') {
                depth += 1;
            } else if tokens[i].is_punct('>') {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    i += 1;
                    break;
                }
            }
            i += 1;
        }
    }
    if !tokens.get(i).is_some_and(|t| t.is_punct('(')) {
        return None;
    }
    let close = find_matching(tokens, i, '(', ')')?;
    Some((i, close))
}

fn params_have_role(params: &[Tok]) -> bool {
    for (i, tok) in params.iter().enumerate() {
        if tok.as_ident().is_some_and(is_role_ident)
            && params.get(i + 1).is_some_and(|t| t.is_punct(':'))
        {
            return true;
        }
    }
    false
}

fn check_role_fn_fallbacks(path: &str, fn_name: &str, body: &[Tok], out: &mut Vec<Finding>) {
    let fn_is_engine = is_engine_routing_fn(fn_name);
    for (i, tok) in body.iter().enumerate() {
        if tok
            .as_ident()
            .is_some_and(|m| matches!(m, "unwrap_or" | "unwrap_or_else"))
            && i > 0
            && body[i - 1].is_punct('.')
            && body.get(i + 1).is_some_and(|t| t.is_punct('('))
            && let Some(end) = find_matching(body, i + 1, '(', ')')
        {
            let args = &body[i + 2..end];
            let engine_ctx = fn_is_engine || receiver_mentions_engine(body, i - 1);
            if slice_contains_engine_fallback_value(args, engine_ctx)
                || args.iter().any(|t| t.is_ident("DEFAULT_ENGINE"))
            {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::FallbackEnginePin,
                    detail: "role resolution falls back to a hardcoded engine literal instead of settings schema default".into(),
                });
            }
        }
        if tok.is_ident("Engine")
            && body
                .get(i + 1)
                .is_some_and(|t| t.kind == TokKind::ColonColon)
            && body.get(i + 2).is_some_and(|t| t.is_ident("default"))
        {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::FallbackEnginePin,
                detail: "role resolution uses hardcoded Engine::default() outside settings schema"
                    .into(),
            });
        }
    }
}

fn receiver_mentions_engine(body: &[Tok], dot_idx: usize) -> bool {
    let start = dot_idx.saturating_sub(12);
    body[start..dot_idx]
        .iter()
        .rev()
        .take_while(|t| !t.is_punct(';') && !t.is_punct('{') && !t.is_punct('}'))
        .any(|t| {
            t.as_ident().is_some_and(|id| {
                let lower = id.to_ascii_lowercase();
                lower.contains("engine") || lower.contains("route")
            })
        })
}

fn slice_contains_engine_fallback_value(slice: &[Tok], allow_any_name: bool) -> bool {
    for (i, tok) in slice.iter().enumerate() {
        if tok.is_ident("Engine")
            && slice
                .get(i + 1)
                .is_some_and(|t| t.kind == TokKind::ColonColon)
            && slice
                .get(i + 2)
                .and_then(Tok::as_ident)
                .is_some_and(|v| v.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
        {
            return true;
        }
        if allow_any_name
            && let Some(s) = tok.as_str()
            && !is_engine_placeholder(s)
            && (is_engine_name_literal(s) || !s.contains(char::is_whitespace))
            && !is_effort_literal(s)
        {
            return true;
        }
    }
    false
}

fn check_constants(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
    for (i, tok) in tokens.iter().enumerate() {
        if !(tok.is_ident("const") || tok.is_ident("static")) {
            continue;
        }
        let Some(name) = tokens.get(i + 1).and_then(Tok::as_ident) else {
            continue;
        };
        let Some(eq) = find_top_level_punct(tokens, i + 2, '=', &[(';'), ('{')]) else {
            continue;
        };
        let Some(semi) = find_top_level_punct(tokens, eq + 1, ';', &[]) else {
            continue;
        };
        let rhs = &tokens[eq + 1..semi];
        if is_role_engine_const(name) && slice_contains_engine_fallback_value(rhs, true) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::FallbackEnginePin,
                detail: format!("constant `{name}` pins a role/fallback engine outside settings"),
            });
        } else if is_effort_const(name) && rhs_pins_effort(rhs) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedEffortPin,
                detail: format!("constant `{name}` pins an effort level outside settings"),
            });
        } else if is_model_const(name) && rhs_pins_model(rhs) {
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

fn check_effort_and_model_pins(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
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
            let rhs = rhs_preview(&tokens[i + 2..]);
            if is_effort_name && rhs_pins_effort(rhs) {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::HardcodedEffortPin,
                    detail: format!("`{id}` pinned to a hardcoded effort level outside settings"),
                });
            } else if is_model_name
                && ((id == "default_model" && rhs_pins_model(rhs))
                    || (id == "model" && rhs_pins_some_model(rhs)))
            {
                out.push(Finding {
                    path: path.to_owned(),
                    line: tok.line,
                    kind: Kind::HardcodedModelPin,
                    detail: format!("`{id}` pinned to a hardcoded model string outside settings"),
                });
            }
        }

        if let Some((unwrap_line, args)) = trailing_unwrap_or(tokens, i + 1) {
            if is_effort_name && rhs_pins_effort(args) {
                out.push(Finding {
                    path: path.to_owned(),
                    line: unwrap_line,
                    kind: Kind::HardcodedEffortPin,
                    detail: format!("`{id}` falls back to a hardcoded effort level"),
                });
            } else if is_model_name && rhs_pins_model(args) {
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

fn rhs_pins_effort(rhs: &[Tok]) -> bool {
    let rhs = unwrap_closure(rhs);
    if rhs
        .first()
        .and_then(Tok::as_str)
        .is_some_and(is_effort_literal)
    {
        return true;
    }
    if rhs.len() >= 3
        && rhs[0].is_ident("Some")
        && rhs[1].is_punct('(')
        && let Some(end) = find_matching(rhs, 1, '(', ')')
    {
        return rhs_pins_effort(&rhs[2..end]);
    }
    if rhs.len() >= 3
        && rhs[0].is_ident("Effort")
        && rhs[1].kind == TokKind::ColonColon
        && rhs[2]
            .as_ident()
            .is_some_and(|v| matches!(v, "Low" | "Medium" | "High" | "Xhigh" | "Max"))
    {
        return true;
    }
    rhs.len() >= 5
        && rhs[0].is_ident("String")
        && rhs[1].kind == TokKind::ColonColon
        && rhs[2].is_ident("from")
        && rhs[3].is_punct('(')
        && rhs[4].as_str().is_some_and(is_effort_literal)
}

fn rhs_pins_some_model(rhs: &[Tok]) -> bool {
    let rhs = unwrap_closure(rhs);
    if rhs.len() >= 3
        && rhs[0].is_ident("Some")
        && rhs[1].is_punct('(')
        && let Some(end) = find_matching(rhs, 1, '(', ')')
    {
        return rhs_pins_model(&rhs[2..end]);
    }
    false
}

fn rhs_pins_model(rhs: &[Tok]) -> bool {
    let rhs = unwrap_closure(rhs);
    if rhs
        .first()
        .and_then(Tok::as_str)
        .is_some_and(|s| !is_model_placeholder(s))
    {
        return true;
    }
    if rhs.len() >= 3
        && rhs[0].is_ident("Some")
        && rhs[1].is_punct('(')
        && let Some(end) = find_matching(rhs, 1, '(', ')')
    {
        return rhs_pins_model(&rhs[2..end]);
    }
    rhs.len() >= 5
        && rhs[0].is_ident("String")
        && rhs[1].kind == TokKind::ColonColon
        && rhs[2].is_ident("from")
        && rhs[3].is_punct('(')
        && rhs[4].as_str().is_some_and(|s| !is_model_placeholder(s))
}

fn unwrap_closure(rhs: &[Tok]) -> &[Tok] {
    if rhs.len() >= 2 && rhs[0].is_punct('|') && rhs[1].is_punct('|') {
        &rhs[2..]
    } else {
        rhs
    }
}

fn trailing_unwrap_or(tokens: &[Tok], mut idx: usize) -> Option<(usize, &[Tok])> {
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
        return Some((tokens[idx + 1].line, &tokens[idx + 3..end]));
    }
    None
}

fn check_cli_and_env_pins(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
    static EFFORT_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:--effort[=\s]+|model_reasoning_effort\s*=\s*\x22?|CLAUDE_CODE_EFFORT_LEVEL\s*=\s*\x22?)(low|medium|high|xhigh|max)\b")
            .expect("effort flag regex compiles")
    });
    static MODEL_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"--model=([A-Za-z0-9._:@/-]+)").expect("model flag regex compiles")
    });

    for (i, tok) in tokens.iter().enumerate() {
        let Some(s) = tok.as_str() else {
            continue;
        };
        if EFFORT_FLAG_RE.is_match(s) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedEffortPin,
                detail: "hardcoded effort flag or config string in Rust code".into(),
            });
        }
        if let Some(cap) = MODEL_FLAG_RE.captures(s)
            && !is_model_placeholder(&cap[1])
        {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedModelPin,
                detail: "hardcoded --model flag value in Rust code".into(),
            });
        }
        if s == "--effort" && next_arg_literal(tokens, i).is_some_and(is_effort_literal) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedEffortPin,
                detail: "hardcoded `--effort` argument literal in Rust code".into(),
            });
        }
        if s == "--model" && next_arg_literal(tokens, i).is_some_and(|v| !is_model_placeholder(v)) {
            out.push(Finding {
                path: path.to_owned(),
                line: tok.line,
                kind: Kind::HardcodedModelPin,
                detail: "hardcoded `--model` argument literal in Rust code".into(),
            });
        }
        if s == "CLAUDE_CODE_EFFORT_LEVEL"
            && next_arg_literal(tokens, i).is_some_and(is_effort_literal)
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
    if tokens.get(flag_idx + 1).is_some_and(|t| t.is_punct(','))
        && let Some(val) = tokens.get(flag_idx + 2).and_then(Tok::as_str)
    {
        return Some(val);
    }
    if tokens.get(flag_idx + 1).is_some_and(|t| t.is_punct(')'))
        && tokens.get(flag_idx + 2).is_some_and(|t| t.is_punct('.'))
        && tokens.get(flag_idx + 3).is_some_and(|t| t.is_ident("arg"))
        && tokens.get(flag_idx + 4).is_some_and(|t| t.is_punct('('))
        && let Some(val) = tokens.get(flag_idx + 5).and_then(Tok::as_str)
    {
        return Some(val);
    }
    None
}
