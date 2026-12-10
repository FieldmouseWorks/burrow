//! Role-pattern, scrutinee, and conditional recognition helpers for Rust
//! `burrow-house role-policy` analysis, independent of local variable naming.

use super::rust_lex::{Tok, TokKind, find_matching, find_top_level_punct};
use crate::policy::is_valid_engine_name;

pub(crate) fn is_role_ident(name: &str) -> bool {
    matches!(name, "role" | "role_name" | "role_key")
}

pub(crate) fn is_policy_value_ident(name: &str) -> bool {
    matches!(
        name,
        "engine" | "model" | "effort" | "engine_name" | "model_name" | "effort_level"
    )
}

pub(crate) fn scrutinee_is_policy_value(tokens: &[Tok]) -> bool {
    tokens
        .iter()
        .any(|t| t.as_ident().is_some_and(is_policy_value_ident))
}

pub(crate) fn is_parser_fn(name: &str) -> bool {
    matches!(
        name,
        "parse" | "from_str" | "try_from" | "deserialize" | "validate" | "normalize"
    ) || name.starts_with("parse_")
}

pub(crate) fn is_known_role_literal(s: &str) -> bool {
    matches!(
        s,
        "judge"
            | "advisory"
            | "machine-inbox"
            | "manual"
            | "renovate-sweep"
            | "watchdog"
            | "planner"
            | "plan"
            | "review"
            | "reviewer"
            | "worker"
            | "fix"
            | "fixer"
            | "triage"
            | "stuck"
            | "inbox"
            | "update"
            | "backup"
            | "firmware"
            | "steward"
            | "autoland"
            | "builder"
            | "coder"
            | "implementer"
            | "researcher"
    )
}

fn is_known_role_variant(name: &str) -> bool {
    matches!(
        name,
        "Judge"
            | "Advisory"
            | "MachineInbox"
            | "Manual"
            | "RenovateSweep"
            | "Watchdog"
            | "Planner"
            | "Plan"
            | "Review"
            | "Reviewer"
            | "Worker"
            | "Fix"
            | "Fixer"
            | "Triage"
            | "Stuck"
            | "Inbox"
            | "Update"
            | "Backup"
            | "Firmware"
            | "Steward"
            | "Autoland"
            | "Builder"
            | "Coder"
            | "Implementer"
            | "Researcher"
    )
}

pub(crate) fn contains_known_role_variant(slice: &[Tok]) -> bool {
    slice.windows(3).any(|w| {
        w[0].is_ident("Role")
            && w[1].kind == TokKind::ColonColon
            && w[2].as_ident().is_some_and(is_known_role_variant)
    })
}

pub(crate) fn is_role_scrutinee(tokens: &[Tok]) -> bool {
    tokens
        .iter()
        .any(|t| t.as_ident().is_some_and(is_role_ident))
        && !scrutinee_is_policy_value(tokens)
}

pub(crate) fn cond_compares_non_policy_to_known_role(cond: &[Tok]) -> bool {
    if scrutinee_is_policy_value(cond) {
        return false;
    }
    if contains_known_role_variant(cond) {
        return true;
    }
    cond_compared_strings(cond)
        .into_iter()
        .any(is_known_role_literal)
}

pub(crate) fn cond_compares_non_policy_to_any_str(cond: &[Tok]) -> Option<&str> {
    if scrutinee_is_policy_value(cond) {
        return None;
    }
    cond_compared_strings(cond).into_iter().next()
}

fn cond_compared_strings(cond: &[Tok]) -> Vec<&str> {
    let mut out = Vec::new();
    for (i, tok) in cond.iter().enumerate() {
        if matches!(tok.kind, TokKind::EqEq | TokKind::NotEq) {
            if let Some(s) = extract_leading_str(&cond[i + 1..]) {
                out.push(s);
            }
            if let Some(s) = extract_trailing_str(&cond[..i]) {
                out.push(s);
            }
        } else if tok.is_ident("matches")
            && cond.get(i + 1).is_some_and(|t| t.is_punct('!'))
            && cond.get(i + 2).is_some_and(|t| t.is_punct('('))
            && let Some(end) = find_matching(cond, i + 2, '(', ')')
        {
            for t in &cond[i + 3..end] {
                if let Some(s) = t.as_str() {
                    out.push(s);
                }
            }
        } else if tok.as_ident().is_some_and(|id| {
            matches!(
                id,
                "starts_with" | "ends_with" | "eq_ignore_ascii_case" | "contains"
            )
        }) && i >= 2
            && cond[i - 1].is_punct('.')
            && cond.get(i + 1).is_some_and(|t| t.is_punct('('))
            && let Some(end) = find_matching(cond, i + 1, '(', ')')
        {
            for t in &cond[i + 2..end] {
                if let Some(s) = t.as_str() {
                    out.push(s);
                }
            }
        } else if tok.is_punct('=')
            && !matches!(
                cond.get(i.saturating_sub(1)).map(|t| &t.kind),
                Some(TokKind::Punct('=' | '!' | '<' | '>'))
            )
            && cond[..i].iter().any(|t| t.is_ident("let"))
        {
            for t in &cond[..i] {
                if let Some(s) = t.as_str() {
                    out.push(s);
                }
            }
        }
    }
    out
}

fn extract_leading_str(slice: &[Tok]) -> Option<&str> {
    if let Some(s) = slice.first().and_then(Tok::as_str) {
        return Some(s);
    }
    if slice.len() >= 4 && slice[0].is_ident("Some") && slice[1].is_punct('(') {
        return slice[2].as_str();
    }
    None
}

fn extract_trailing_str(slice: &[Tok]) -> Option<&str> {
    if let Some(s) = slice.last().and_then(Tok::as_str) {
        return Some(s);
    }
    if slice.len() >= 4
        && slice[slice.len() - 1].is_punct(')')
        && slice[slice.len() - 3].is_punct('(')
        && slice[slice.len() - 4].is_ident("Some")
    {
        return slice[slice.len() - 2].as_str();
    }
    None
}

pub(crate) fn slice_has_nonmatching_engine_enum(slice: &[Tok], compared_lit: &str) -> bool {
    slice.windows(3).any(|w| {
        w[0].is_ident("Engine")
            && w[1].kind == TokKind::ColonColon
            && w[2].as_ident().is_some_and(|v| {
                v.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                    && !v.eq_ignore_ascii_case(compared_lit)
            })
    })
}

pub(crate) fn condition_matches_role_literal(cond: &[Tok]) -> bool {
    if !cond.iter().any(|t| t.as_ident().is_some_and(is_role_ident)) {
        return false;
    }
    for (i, tok) in cond.iter().enumerate() {
        if matches!(tok.kind, TokKind::EqEq | TokKind::NotEq) {
            let lhs = &cond[..i];
            let rhs = &cond[i + 1..];
            if (ends_with_role_expr(lhs) && extract_leading_str(rhs).is_some())
                || (extract_trailing_str(lhs).is_some() && starts_with_role_expr(rhs))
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

pub(crate) fn match_arms_have_string_pattern(body: &[Tok]) -> bool {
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

fn arm_rhs_end(body: &[Tok], start: usize) -> usize {
    if start >= body.len() {
        return start;
    }
    if body[start].is_punct('{')
        && let Some(close) = find_matching(body, start, '{', '}')
    {
        return close + 1;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < body.len() {
        match body[i].kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => depth = depth.saturating_sub(1),
            TokKind::Punct(',') if depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    body.len()
}

pub(crate) fn match_arms_have_known_role_pattern(body: &[Tok]) -> bool {
    let mut depth = 0usize;
    let mut pat_start = 0usize;
    let mut i = 0;
    while i < body.len() {
        match body[i].kind {
            TokKind::Punct('(' | '{' | '[') => {
                depth += 1;
                i += 1;
            }
            TokKind::Punct(')' | '}' | ']') => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            TokKind::FatArrow if depth == 0 => {
                let pat = &body[pat_start..i];
                if pat
                    .iter()
                    .any(|t| t.as_str().is_some_and(is_known_role_literal))
                    || contains_known_role_variant(pat)
                {
                    return true;
                }
                let end = arm_rhs_end(body, i + 1);
                i = if body.get(end).is_some_and(|t| t.is_punct(',')) {
                    end + 1
                } else {
                    end
                };
                pat_start = i;
            }
            _ => i += 1,
        }
    }
    false
}

pub(crate) fn match_arms_map_nonmatching_engine_enum(body: &[Tok]) -> bool {
    let mut depth = 0usize;
    let mut pat_start = 0usize;
    let mut saw_str_pat = false;
    let mut has_nonmatching_enum = false;
    let mut i = 0;
    while i < body.len() {
        match body[i].kind {
            TokKind::Punct('(' | '{' | '[') => {
                depth += 1;
                i += 1;
            }
            TokKind::Punct(')' | '}' | ']') => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            TokKind::FatArrow if depth == 0 => {
                let pat = &body[pat_start..i];
                let pat_strs: Vec<&str> = pat.iter().filter_map(Tok::as_str).collect();
                if !pat_strs.is_empty() {
                    saw_str_pat = true;
                }
                let rhs_start = i + 1;
                let rhs_end = arm_rhs_end(body, rhs_start);
                let rhs = &body[rhs_start..rhs_end];
                if rhs.windows(3).any(|w| {
                    w[0].is_ident("Engine")
                        && w[1].kind == TokKind::ColonColon
                        && w[2].as_ident().is_some_and(|v| {
                            v.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                                && !pat_strs.iter().any(|p| v.eq_ignore_ascii_case(p))
                        })
                }) {
                    has_nonmatching_enum = true;
                }
                i = if body.get(rhs_end).is_some_and(|t| t.is_punct(',')) {
                    rhs_end + 1
                } else {
                    rhs_end
                };
                pat_start = i;
            }
            _ => i += 1,
        }
    }
    saw_str_pat && has_nonmatching_enum
}

pub(crate) fn extract_returned_engine_str(mut slice: &[Tok]) -> Option<&str> {
    while slice.len() >= 2
        && slice.first().is_some_and(|t| t.is_punct('{'))
        && slice.last().is_some_and(|t| t.is_punct('}'))
        && find_matching(slice, 0, '{', '}') == Some(slice.len() - 1)
    {
        slice = &slice[1..slice.len() - 1];
    }
    while slice.last().is_some_and(|t| t.is_punct(';')) {
        slice = &slice[..slice.len() - 1];
    }
    if slice.first().is_some_and(|t| t.is_ident("return")) {
        slice = &slice[1..];
    }
    let val = slice
        .first()
        .and_then(Tok::as_str)
        .or_else(|| {
            (slice.len() >= 3
                && slice[0]
                    .as_ident()
                    .is_some_and(|id| matches!(id, "Some" | "Ok"))
                && slice[1].is_punct('('))
            .then(|| slice[2].as_str())
            .flatten()
        })
        .or_else(|| {
            (slice.len() >= 5
                && slice[0].as_ident().is_some()
                && slice[1].kind == TokKind::ColonColon
                && slice[2]
                    .as_ident()
                    .is_some_and(|id| matches!(id, "from" | "Borrowed" | "Owned"))
                && slice[3].is_punct('('))
            .then(|| slice[4].as_str())
            .flatten()
        })?;
    is_valid_engine_name(val).then_some(val)
}

pub(crate) fn slice_assigns_nonmatching_engine_str(slice: &[Tok], excluded: &[&str]) -> bool {
    for (i, tok) in slice.iter().enumerate() {
        if !tok.is_ident("engine") {
            continue;
        }
        if slice
            .get(i + 1)
            .is_some_and(|op| op.is_punct('=') || op.is_punct(':'))
        {
            let rhs = &slice[i + 2..];
            if let Some(val) = extract_returned_engine_str(rhs)
                && !excluded.contains(&val)
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn match_arms_map_str_to_engine_str(body: &[Tok], strong_engine_ctx: bool) -> bool {
    let mut depth = 0usize;
    let mut pat_start = 0usize;
    let mut saw_str_pat = false;
    let mut has_engine_str = false;
    let mut i = 0;
    while i < body.len() {
        match body[i].kind {
            TokKind::Punct('(' | '{' | '[') => {
                depth += 1;
                i += 1;
            }
            TokKind::Punct(')' | '}' | ']') => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            TokKind::FatArrow if depth == 0 => {
                let pat = &body[pat_start..i];
                let pat_strs: Vec<&str> = pat.iter().filter_map(Tok::as_str).collect();
                if !pat_strs.is_empty() {
                    saw_str_pat = true;
                }
                let rhs_start = i + 1;
                let rhs_end = arm_rhs_end(body, rhs_start);
                let rhs = &body[rhs_start..rhs_end];
                if (strong_engine_ctx
                    && extract_returned_engine_str(rhs).is_some_and(|v| !pat_strs.contains(&v)))
                    || slice_assigns_nonmatching_engine_str(rhs, &pat_strs)
                {
                    has_engine_str = true;
                }
                i = if body.get(rhs_end).is_some_and(|t| t.is_punct(',')) {
                    rhs_end + 1
                } else {
                    rhs_end
                };
                pat_start = i;
            }
            _ => i += 1,
        }
    }
    saw_str_pat && has_engine_str
}

pub(crate) fn slice_has_str_dispatch(slice: &[Tok]) -> bool {
    for (i, tok) in slice.iter().enumerate() {
        if tok.is_ident("if")
            && let Some(open) = find_top_level_punct(slice, i + 1, '{', &[(';')])
        {
            let cond = &slice[i + 1..open];
            if condition_matches_role_literal(cond)
                || cond_compares_non_policy_to_known_role(cond)
                || cond_compares_non_policy_to_any_str(cond).is_some()
            {
                return true;
            }
        } else if tok.is_ident("match")
            && let Some(open) = find_top_level_punct(slice, i + 1, '{', &[(';')])
            && let Some(close) = find_matching(slice, open, '{', '}')
        {
            let scrutinee = &slice[i + 1..open];
            let mbody = &slice[open + 1..close];
            if !scrutinee_is_policy_value(scrutinee)
                && (match_arms_have_string_pattern(mbody)
                    || match_arms_have_known_role_pattern(mbody))
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn body_branches_on_role(body: &[Tok]) -> bool {
    for (i, tok) in body.iter().enumerate() {
        if tok.is_ident("if")
            && let Some(open) = find_top_level_punct(body, i + 1, '{', &[(';')])
        {
            let cond = &body[i + 1..open];
            if condition_matches_role_literal(cond) || cond_compares_non_policy_to_known_role(cond)
            {
                return true;
            }
        } else if tok.is_ident("match")
            && let Some(open) = find_top_level_punct(body, i + 1, '{', &[(';')])
            && let Some(close) = find_matching(body, open, '{', '}')
        {
            let scrutinee = &body[i + 1..open];
            let mbody = &body[open + 1..close];
            if !scrutinee_is_policy_value(scrutinee)
                && ((is_role_scrutinee(scrutinee) && match_arms_have_string_pattern(mbody))
                    || match_arms_have_known_role_pattern(mbody))
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn is_direct_role_conditional(rhs: &[Tok]) -> bool {
    if rhs.first().is_some_and(|t| t.is_ident("if"))
        && let Some(open) = find_top_level_punct(rhs, 1, '{', &[(';')])
    {
        let cond = &rhs[1..open];
        return condition_matches_role_literal(cond)
            || cond_compares_non_policy_to_known_role(cond);
    }
    if rhs.first().is_some_and(|t| t.is_ident("match"))
        && let Some(open) = find_top_level_punct(rhs, 1, '{', &[(';')])
        && let Some(close) = find_matching(rhs, open, '{', '}')
    {
        let scrutinee = &rhs[1..open];
        let body = &rhs[open + 1..close];
        return !scrutinee_is_policy_value(scrutinee)
            && ((is_role_scrutinee(scrutinee)
                && (match_arms_have_string_pattern(body)
                    || match_arms_have_known_role_pattern(body)))
                || match_arms_have_known_role_pattern(body)
                || match_arms_map_nonmatching_engine_enum(body));
    }
    false
}
