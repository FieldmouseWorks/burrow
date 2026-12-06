//! Rust source analyzer for `burrow-house role-policy`.
//!
//! Strips inline `#[cfg(test)]` blocks before tokenizing so test fixtures
//! never trigger false positives, while keeping exact 1-based line numbers.

use super::rust_lex::{Tok, TokKind, find_matching, find_top_level_punct, tokenize};
use super::rust_pins::{
    check_cli_and_env_pins, check_constants, check_effort_and_model_pins, resolve_binding,
    rhs_pins_engine,
};
use super::rust_role::{
    body_branches_on_role, cond_compares_non_policy_to_any_str,
    cond_compares_non_policy_to_known_role, condition_matches_role_literal,
    extract_returned_engine_str, is_parser_fn, is_role_ident, is_role_scrutinee,
    match_arms_have_known_role_pattern, match_arms_have_string_pattern,
    match_arms_map_nonmatching_engine_enum, match_arms_map_str_to_engine_str,
    scrutinee_is_policy_value, slice_assigns_nonmatching_engine_str,
    slice_has_nonmatching_engine_enum,
};
use crate::policy::{
    Finding, Kind, contains_model_id, is_engine_placeholder, is_settings_schema,
    is_standard_effort_word, is_valid_engine_name, is_value_placeholder,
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
    let Some(close_brace) = find_matching(tokens, open_brace, '{', '}') else {
        return;
    };
    let body = &tokens[open_brace + 1..close_brace];
    let else_body = find_else_block(tokens, close_brace + 1);
    let line = tokens[start].line;
    let fn_name = enclosing_fn_name(tokens, start);
    if fn_name.is_some_and(is_parser_fn) {
        return;
    }

    let role_cond =
        condition_matches_role_literal(cond) || cond_compares_non_policy_to_known_role(cond);
    if !role_cond {
        let strong_engine_ctx = is_strong_engine_ctx(tokens, start, fn_name);
        if let Some(compared_lit) = cond_compares_non_policy_to_any_str(cond)
            && (slice_has_nonmatching_engine_enum(body, compared_lit)
                || else_body
                    .is_some_and(|(_, eb)| slice_has_nonmatching_engine_enum(eb, compared_lit))
                || slice_assigns_nonmatching_engine_str(body, &[compared_lit])
                || else_body.is_some_and(|(_, eb)| {
                    slice_assigns_nonmatching_engine_str(eb, &[compared_lit])
                })
                || (strong_engine_ctx
                    && (extract_returned_engine_str(body).is_some_and(|v| v != compared_lit)
                        || else_body.is_some_and(|(_, eb)| {
                            extract_returned_engine_str(eb).is_some_and(|v| v != compared_lit)
                        }))))
        {
            out.push(Finding {
                path: path.to_owned(),
                line,
                kind: Kind::RoleEngineOverride,
                detail:
                    "role-conditional engine override pinned in code; route via live role settings"
                        .into(),
            });
        }
        return;
    }

    if slice_references_model_or_effort_policy(cond)
        || slice_references_model_or_effort_policy(body)
        || else_body.is_some_and(|(_, b)| slice_references_model_or_effort_policy(b))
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
    let engine_ctx = assigned_to_ident_containing(tokens, start, "engine")
        || fn_name.is_some_and(is_engine_routing_fn);
    let mut visited = Vec::new();
    if block_selects_engine(tokens, open_brace + 1, body, engine_ctx, &mut visited, 0)
        || else_body.is_some_and(|(es, eb)| {
            block_selects_engine(tokens, es, eb, engine_ctx, &mut visited, 0)
        })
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
    if scrutinee_is_policy_value(scrutinee) {
        return;
    }
    let fn_name = enclosing_fn_name(tokens, start);
    if fn_name.is_some_and(is_parser_fn) {
        return;
    }
    let Some(close_brace) = find_matching(tokens, open_brace, '{', '}') else {
        return;
    };
    let body = &tokens[open_brace + 1..close_brace];
    let is_role_match = (is_role_scrutinee(scrutinee)
        && (match_arms_have_string_pattern(body) || match_arms_have_known_role_pattern(body)))
        || match_arms_have_known_role_pattern(body);
    let maps_engine_enum = match_arms_map_nonmatching_engine_enum(body);
    let maps_engine_str =
        match_arms_map_str_to_engine_str(body, is_strong_engine_ctx(tokens, start, fn_name));
    if !is_role_match && !maps_engine_enum && !maps_engine_str {
        return;
    }
    let line = tokens[start].line;
    let effort_ctx = assigned_to_ident_containing(tokens, start, "effort")
        || assigned_to_ident_containing(tokens, start, "model")
        || fn_name.is_some_and(is_effort_or_model_fn);
    let engine_ctx = assigned_to_ident_containing(tokens, start, "engine")
        || fn_name.is_some_and(is_engine_routing_fn);
    let mut visited = Vec::new();
    if is_role_match
        && (slice_references_model_or_effort_policy(body)
            || match_arms_return_effort_literal(body, effort_ctx))
    {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::RoleModelOrEffortRule,
            detail:
                "match on role pins model or effort policy in code; configure via live role settings"
                    .into(),
        });
    } else if maps_engine_enum
        || maps_engine_str
        || block_selects_engine(tokens, open_brace + 1, body, engine_ctx, &mut visited, 0)
    {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::RoleEngineOverride,
            detail: "match on role pins engine policy in code; route via live role settings".into(),
        });
    }
}

fn find_else_block(tokens: &[Tok], mut idx: usize) -> Option<(usize, &[Tok])> {
    if !tokens.get(idx).is_some_and(|t| t.is_ident("else")) {
        return None;
    }
    idx += 1;
    if !tokens.get(idx).is_some_and(|t| t.is_punct('{')) {
        return None;
    }
    let close = find_matching(tokens, idx, '{', '}')?;
    Some((idx + 1, &tokens[idx + 1..close]))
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

fn block_selects_engine<'a>(
    tokens: &'a [Tok],
    slice_start: usize,
    slice: &'a [Tok],
    engine_context: bool,
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if depth > 16 {
        return engine_context;
    }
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
            && is_valid_engine_name(s)
        {
            return true;
        }
        if engine_context
            && let Some(id) = tok.as_ident()
            && !matches!(id, "None" | "Some" | "true" | "false" | "self" | "Self")
            && !visited.contains(&id)
            && let Some((b_start, bound)) = resolve_binding(tokens, slice_start + i, id)
        {
            visited.push(id);
            let found = block_selects_engine(tokens, b_start, bound, true, visited, depth + 1);
            visited.pop();
            if found {
                return true;
            }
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

fn is_effort_or_model_fn(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("effort") || lower.contains("model") || lower.contains("tuning")
}

fn assigned_to_ident_containing(tokens: &[Tok], expr_start: usize, needle: &str) -> bool {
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
                .is_some_and(|id| id.to_ascii_lowercase().contains(needle))
        })
}

pub(crate) fn enclosing_fn_name(tokens: &[Tok], pos: usize) -> Option<&str> {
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

fn match_arms_return_effort_literal(body: &[Tok], effort_context: bool) -> bool {
    let matches_val = |s: &str| {
        if effort_context {
            !is_value_placeholder(s)
        } else {
            is_standard_effort_word(s)
        }
    };
    for (i, tok) in body.iter().enumerate() {
        if tok.kind == TokKind::FatArrow {
            let rhs = &body[i + 1..];
            if rhs.first().and_then(Tok::as_str).is_some_and(matches_val)
                || (rhs.len() >= 3
                    && rhs[0].is_ident("Some")
                    && rhs[1].is_punct('(')
                    && rhs[2].as_str().is_some_and(matches_val))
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
            let (arg_start, fallback_arg) = last_top_level_arg(i + 2, &tokens[i + 2..end]);
            let mut visited = Vec::new();
            if slice_contains_engine_fallback_value(
                tokens,
                arg_start,
                fallback_arg,
                true,
                &mut visited,
                0,
            ) {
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
            && !is_parser_fn(fn_name)
            && let Some((params_open, params_close)) = find_fn_params(tokens, i + 1)
            && let Some(body_open) = find_top_level_punct(tokens, params_close + 1, '{', &[(';')])
            && let Some(body_close) = find_matching(tokens, body_open, '{', '}')
        {
            let params = &tokens[params_open + 1..params_close];
            let body = &tokens[body_open + 1..body_close];
            if params_have_role(params) || body_branches_on_role(body) {
                check_role_fn_fallbacks(path, tokens, fn_name, body_open + 1, body, out);
            }
        }
        i += 1;
    }
}

fn last_top_level_arg(start: usize, mut args: &[Tok]) -> (usize, &[Tok]) {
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
        Some(pos) => (start + pos + 1, &args[pos + 1..]),
        None => (start, args),
    }
}

pub(crate) fn find_fn_params(tokens: &[Tok], start: usize) -> Option<(usize, usize)> {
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

fn is_strong_engine_ctx(tokens: &[Tok], pos: usize, fn_name: Option<&str>) -> bool {
    assigned_to_ident_containing(tokens, pos, "engine")
        || fn_name.is_some_and(|n| {
            let lower = n.to_ascii_lowercase();
            lower.contains("engine") || lower.contains("route")
        })
}

pub(crate) fn enclosing_fn_has_role(tokens: &[Tok], pos: usize) -> bool {
    let mut found = false;
    let mut i = 0;
    while i < pos {
        if tokens[i].is_ident("fn")
            && let Some((po, pc)) = find_fn_params(tokens, i + 1)
            && let Some(bo) = find_top_level_punct(tokens, pc + 1, '{', &[(';')])
            && let Some(bc) = find_matching(tokens, bo, '{', '}')
            && bo < pos
            && pos < bc
        {
            found = params_have_role(&tokens[po + 1..pc]);
        }
        i += 1;
    }
    found
}

pub(crate) fn params_have_role(params: &[Tok]) -> bool {
    for (i, tok) in params.iter().enumerate() {
        if tok.as_ident().is_some_and(is_role_ident)
            && params.get(i + 1).is_some_and(|t| t.is_punct(':'))
        {
            return true;
        }
    }
    false
}

fn check_role_fn_fallbacks(
    path: &str,
    tokens: &[Tok],
    fn_name: &str,
    body_start: usize,
    body: &[Tok],
    out: &mut Vec<Finding>,
) {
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
            let mut visited = Vec::new();
            if slice_contains_engine_fallback_value(
                tokens,
                body_start + i + 2,
                args,
                engine_ctx,
                &mut visited,
                0,
            ) || args.iter().any(|t| t.is_ident("DEFAULT_ENGINE"))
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

pub(crate) fn slice_contains_engine_fallback_value<'a>(
    tokens: &'a [Tok],
    slice_start: usize,
    slice: &'a [Tok],
    allow_any_name: bool,
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if depth > 16 {
        return allow_any_name;
    }
    if allow_any_name && rhs_pins_engine(tokens, slice_start, slice, visited, depth) {
        return true;
    }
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
        {
            return true;
        }
        if allow_any_name
            && let Some(id) = tok.as_ident()
            && !matches!(id, "None" | "Some" | "true" | "false" | "self" | "Self")
            && !visited.contains(&id)
            && let Some((b_start, bound)) = resolve_binding(tokens, slice_start + i, id)
        {
            visited.push(id);
            let found = slice_contains_engine_fallback_value(
                tokens,
                b_start,
                bound,
                true,
                visited,
                depth + 1,
            );
            visited.pop();
            if found {
                return true;
            }
        }
    }
    false
}
