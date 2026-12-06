//! Structural Rust expression, control-flow, and local helper-call evaluator
//! shared by `rust_pins` and `rust` for `burrow-house role-policy`.

use super::rust::{find_fn_params, params_have_role};
use super::rust_lex::{Tok, TokKind, find_matching, find_top_level_punct};
use super::rust_pins::{resolve_binding, single_ident_or_converted};
use super::rust_role::slice_has_str_dispatch;

pub(crate) type RhsPred = for<'a> fn(&'a [Tok], usize, &'a [Tok], &mut Vec<&'a str>, usize) -> bool;

/// Strip outer no-op expression wrappers: `||` closure prefix, leading `&`/`*`,
/// enclosing `(...)`, trailing `?`, and pure string/option conversions like
/// `.into()`, `.to_owned()`, `.to_string()`, `.clone()`, `.as_deref()`, and
/// `.map(str::to_owned)`.
pub(crate) fn strip_expr_wrappers(mut start: usize, mut rhs: &[Tok]) -> (usize, &[Tok]) {
    loop {
        if rhs.len() >= 2 && rhs[0].is_punct('|') && rhs[1].is_punct('|') {
            start += 2;
            rhs = &rhs[2..];
            continue;
        }
        if !rhs.is_empty() && (rhs[0].is_punct('&') || rhs[0].is_punct('*')) {
            start += 1;
            rhs = &rhs[1..];
            continue;
        }
        if rhs.len() >= 2
            && rhs[0].is_punct('(')
            && find_matching(rhs, 0, '(', ')') == Some(rhs.len() - 1)
        {
            start += 1;
            rhs = &rhs[1..rhs.len() - 1];
            continue;
        }
        if rhs.last().is_some_and(|t| t.is_punct('?')) {
            rhs = &rhs[..rhs.len() - 1];
            continue;
        }
        if let Some(trimmed) = strip_trailing_conversion(rhs) {
            rhs = trimmed;
            continue;
        }
        return (start, rhs);
    }
}

fn strip_trailing_conversion(rhs: &[Tok]) -> Option<&[Tok]> {
    if rhs.len() >= 4
        && rhs[rhs.len() - 1].is_punct(')')
        && rhs[rhs.len() - 2].is_punct('(')
        && rhs[rhs.len() - 3].as_ident().is_some_and(|m| {
            matches!(
                m,
                "into"
                    | "to_owned"
                    | "to_string"
                    | "clone"
                    | "cloned"
                    | "copied"
                    | "as_str"
                    | "as_deref"
                    | "as_ref"
            )
        })
        && rhs[rhs.len() - 4].is_punct('.')
    {
        return Some(&rhs[..rhs.len() - 4]);
    }
    if rhs.last().is_some_and(|t| t.is_punct(')'))
        && let Some(open) = find_matching_back(rhs, rhs.len() - 1, '(', ')')
        && open >= 2
        && rhs[open - 1].is_ident("map")
        && rhs[open - 2].is_punct('.')
        && is_pure_string_map(&rhs[open + 1..rhs.len() - 1])
    {
        return Some(&rhs[..open - 2]);
    }
    None
}

fn is_pure_string_map(arg: &[Tok]) -> bool {
    if arg.len() == 3
        && arg[1].kind == TokKind::ColonColon
        && arg[2]
            .as_ident()
            .is_some_and(|m| matches!(m, "to_owned" | "to_string" | "from" | "into"))
    {
        return true;
    }
    arg.len() >= 4
        && arg[0].is_punct('|')
        && arg[2].is_punct('|')
        && arg
            .iter()
            .skip(3)
            .all(|t| t.as_str().is_none() && !t.is_punct('{'))
}

pub(crate) fn unwrap_named_call<'a>(
    start: usize,
    rhs: &'a [Tok],
    names: &[&str],
) -> Option<(usize, &'a [Tok])> {
    if rhs.len() >= 3
        && rhs[0].as_ident().is_some_and(|id| names.contains(&id))
        && rhs[1].is_punct('(')
        && find_matching(rhs, 1, '(', ')') == Some(rhs.len() - 1)
    {
        return Some((start + 2, &rhs[2..rhs.len() - 1]));
    }
    None
}

pub(crate) fn unwrap_from_call(start: usize, rhs: &[Tok]) -> Option<(usize, &[Tok])> {
    if rhs.len() >= 5
        && rhs[1].kind == TokKind::ColonColon
        && rhs[3].is_punct('(')
        && find_matching(rhs, 3, '(', ')') == Some(rhs.len() - 1)
    {
        let ty = rhs[0].as_ident()?;
        let method = rhs[2].as_ident()?;
        if (matches!(ty, "String" | "OsString") && method == "from")
            || (ty == "Cow" && matches!(method, "Borrowed" | "Owned"))
        {
            return Some((start + 4, &rhs[4..rhs.len() - 1]));
        }
    }
    None
}

/// Evaluate structured control-flow expressions (`Err`, `{ ... }`, `if`,
/// `match`, `Ok`). Returns `None` when `rhs` is not one of those forms.
pub(crate) fn eval_structured<'a>(
    tokens: &'a [Tok],
    start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
    pred: RhsPred,
) -> Option<bool> {
    if rhs.len() >= 2 && rhs[0].is_ident("Err") && rhs[1].is_punct('(') {
        return Some(false);
    }
    if rhs.first().is_some_and(|t| t.is_punct('{'))
        && find_matching(rhs, 0, '{', '}') == Some(rhs.len() - 1)
    {
        return Some(block_expr_matches(
            tokens,
            start + 1,
            &rhs[1..rhs.len() - 1],
            visited,
            depth + 1,
            pred,
        ));
    }
    if rhs.first().is_some_and(|t| t.is_ident("if")) {
        return Some(if_branches_match(tokens, start, rhs, visited, depth, pred));
    }
    if rhs.first().is_some_and(|t| t.is_ident("match")) {
        return Some(match_arms_match(tokens, start, rhs, visited, depth, pred));
    }
    if let Some((inner_start, inner)) = unwrap_named_call(start, rhs, &["Ok"]) {
        return Some(pred(tokens, inner_start, inner, visited, depth + 1));
    }
    None
}

/// Check whether a Rust block (function body, `if` branch, or `{ ... }` expr)
/// returns or yields a value satisfying `pred`, checking both explicit
/// `return <expr>` statements and the trailing expression.
pub(crate) fn block_expr_matches<'a>(
    tokens: &'a [Tok],
    body_start: usize,
    body: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
    pred: RhsPred,
) -> bool {
    if body.is_empty() {
        return false;
    }
    if depth > 16 {
        return true;
    }
    if scan_returns(tokens, body_start, body, visited, depth, pred) {
        return true;
    }
    let tail_offset = trailing_block_expr_offset(body);
    if tail_offset < body.len() {
        return pred(
            tokens,
            body_start + tail_offset,
            &body[tail_offset..],
            visited,
            depth + 1,
        );
    }
    false
}

fn scan_returns<'a>(
    tokens: &'a [Tok],
    body_start: usize,
    body: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
    pred: RhsPred,
) -> bool {
    let mut i = 0;
    while i < body.len() {
        if body[i].is_ident("fn")
            && let Some((_, pc)) = find_fn_params(body, i + 1)
            && let Some(bo) = find_top_level_punct(body, pc + 1, '{', &[(';')])
            && let Some(bc) = find_matching(body, bo, '{', '}')
        {
            i = bc + 1;
            continue;
        }
        if body[i].is_punct('|')
            && let Some(after_closure) = skip_closure_block(body, i)
        {
            i = after_closure;
            continue;
        }
        if body[i].is_ident("return") {
            let expr_start = i + 1;
            let expr_end = find_return_expr_end(body, expr_start);
            if expr_end > expr_start
                && pred(
                    tokens,
                    body_start + expr_start,
                    &body[expr_start..expr_end],
                    visited,
                    depth + 1,
                )
            {
                return true;
            }
            i = expr_end;
            continue;
        }
        i += 1;
    }
    false
}

fn skip_closure_block(body: &[Tok], pipe_idx: usize) -> Option<usize> {
    let mut j = pipe_idx + 1;
    let limit = body.len().min(pipe_idx + 24);
    while j < limit {
        if body[j].is_punct(';') || body[j].is_punct('{') || body[j].is_punct('}') {
            return None;
        }
        if body[j].is_punct('|') {
            let mut k = j + 1;
            if body.get(k).is_some_and(|t| t.is_punct('-'))
                && body.get(k + 1).is_some_and(|t| t.is_punct('>'))
            {
                k = find_top_level_punct(body, k + 2, '{', &[(';')])?;
            }
            if body.get(k).is_some_and(|t| t.is_punct('{')) {
                let close = find_matching(body, k, '{', '}')?;
                return Some(close + 1);
            }
            return None;
        }
        j += 1;
    }
    None
}

fn find_return_expr_end(body: &[Tok], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < body.len() {
        match body[i].kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => {
                if depth == 0 {
                    return i;
                }
                depth -= 1;
            }
            TokKind::Punct(';' | ',') if depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    body.len()
}

fn trailing_block_expr_offset(body: &[Tok]) -> usize {
    let mut tail_start = 0usize;
    let mut i = 0usize;
    while i < body.len() {
        if body[i].is_ident("if")
            && let Some(end) = skip_if_chain(body, i)
        {
            if end < body.len() && is_stmt_boundary_after_block(&body[end]) {
                tail_start = if body[end].is_punct(';') {
                    end + 1
                } else {
                    end
                };
                i = tail_start;
                continue;
            }
            return tail_start;
        }
        if body[i].is_ident("match")
            && let Some(open) = find_top_level_punct(body, i + 1, '{', &[(';')])
            && let Some(close) = find_matching(body, open, '{', '}')
        {
            let end = close + 1;
            if end < body.len() && is_stmt_boundary_after_block(&body[end]) {
                tail_start = if body[end].is_punct(';') {
                    end + 1
                } else {
                    end
                };
                i = tail_start;
                continue;
            }
            return tail_start;
        }
        if body[i].as_ident().is_some_and(|k| {
            matches!(
                k,
                "for" | "while" | "loop" | "fn" | "struct" | "enum" | "impl"
            )
        }) && let Some(open) = find_top_level_punct(body, i + 1, '{', &[(';')])
            && let Some(close) = find_matching(body, open, '{', '}')
        {
            tail_start = close + 1;
            i = tail_start;
            continue;
        }
        if let Some(semi) = find_top_level_punct(body, i, ';', &[]) {
            tail_start = semi + 1;
            i = tail_start;
        } else {
            break;
        }
    }
    tail_start
}

fn is_stmt_boundary_after_block(next: &Tok) -> bool {
    !next.is_punct('.') && !next.is_punct('?')
}

fn skip_if_chain(tokens: &[Tok], mut idx: usize) -> Option<usize> {
    loop {
        let open = find_top_level_punct(tokens, idx + 1, '{', &[(';')])?;
        let close = find_matching(tokens, open, '{', '}')?;
        let after = close + 1;
        if tokens.get(after).is_some_and(|t| t.is_ident("else")) {
            if tokens.get(after + 1).is_some_and(|t| t.is_ident("if")) {
                idx = after + 1;
                continue;
            }
            if tokens.get(after + 1).is_some_and(|t| t.is_punct('{')) {
                let else_close = find_matching(tokens, after + 1, '{', '}')?;
                return Some(else_close + 1);
            }
        }
        return Some(after);
    }
}

pub(crate) fn if_branches_match<'a>(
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
    if block_expr_matches(
        tokens,
        rhs_start + open + 1,
        &rhs[open + 1..close],
        visited,
        depth + 1,
        pred,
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
            return block_expr_matches(
                tokens,
                rhs_start + after + 2,
                &rhs[after + 2..else_close],
                visited,
                depth + 1,
                pred,
            );
        }
    }
    false
}

pub(crate) fn match_arms_match<'a>(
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
    let body = &rhs[open + 1..close];
    let body_abs = rhs_start + open + 1;
    let mut i = 0;
    let mut delim_depth = 0usize;
    while i < body.len() {
        match body[i].kind {
            TokKind::Punct('(' | '{' | '[') => {
                delim_depth += 1;
                i += 1;
            }
            TokKind::Punct(')' | '}' | ']') => {
                delim_depth = delim_depth.saturating_sub(1);
                i += 1;
            }
            TokKind::FatArrow if delim_depth == 0 => {
                let arm_start = i + 1;
                let arm_end = find_match_arm_end(body, arm_start);
                if pred(
                    tokens,
                    body_abs + arm_start,
                    &body[arm_start..arm_end],
                    visited,
                    depth + 1,
                ) {
                    return true;
                }
                i = arm_end;
                if body.get(i).is_some_and(|t| t.is_punct(',')) {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    false
}

fn find_match_arm_end(body: &[Tok], start: usize) -> usize {
    if start >= body.len() {
        return start;
    }
    if body[start].is_punct('{')
        && let Some(close) = find_matching(body, start, '{', '}')
    {
        return close + 1;
    }
    if body[start].is_ident("if")
        && let Some(end) = skip_if_chain(body, start)
    {
        return end;
    }
    if body[start].is_ident("match")
        && let Some(open) = find_top_level_punct(body, start + 1, '{', &[(';')])
        && let Some(close) = find_matching(body, open, '{', '}')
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

/// Follow a local function or method call (`helper(role)`, `self.helper(role)`,
/// `Self::helper(role)`, `Router::helper(role)`) into its body in the same file,
/// guarded by `visited` and `depth`.
pub(crate) fn call_helper_matches<'a>(
    tokens: &'a [Tok],
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
    pred: RhsPred,
) -> bool {
    let Some(name) = extract_call_name(rhs) else {
        return false;
    };
    if visited.contains(&name) {
        return false;
    }
    let bodies = resolve_local_fn_bodies(tokens, name);
    if bodies.is_empty() {
        return false;
    }
    visited.push(name);
    let mut matched = false;
    for (body_start, body, _) in bodies {
        if block_expr_matches(tokens, body_start, body, visited, depth + 1, pred) {
            matched = true;
            break;
        }
    }
    visited.pop();
    matched
}

/// Whether `rhs` (directly, via a local binding, or through a local helper call)
/// dispatches on a role parameter or compares/matches a non-policy value against
/// string literals (including custom role keys).
pub(crate) fn rhs_has_role_or_str_dispatch<'a>(
    tokens: &'a [Tok],
    rhs_start: usize,
    rhs: &'a [Tok],
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if depth > 16 || rhs.is_empty() {
        return false;
    }
    let (rhs_start, rhs) = strip_expr_wrappers(rhs_start, rhs);
    if slice_has_str_dispatch(rhs) {
        return true;
    }
    if let Some(res) = eval_structured(
        tokens,
        rhs_start,
        rhs,
        visited,
        depth,
        rhs_has_role_or_str_dispatch,
    ) {
        return res;
    }
    if let Some((inner_start, inner)) = unwrap_named_call(rhs_start, rhs, &["Some"]) {
        return rhs_has_role_or_str_dispatch(tokens, inner_start, inner, visited, depth + 1);
    }
    if let Some(id) = single_ident_or_converted(rhs)
        && !visited.contains(&id)
        && let Some((b_start, bound)) = resolve_binding(tokens, rhs_start, id)
    {
        visited.push(id);
        let found = rhs_has_role_or_str_dispatch(tokens, b_start, bound, visited, depth + 1);
        visited.pop();
        return found;
    }
    if let Some(name) = extract_call_name(rhs)
        && !visited.contains(&name)
    {
        let bodies = resolve_local_fn_bodies(tokens, name);
        if bodies.iter().any(|(_, _, has_dispatch)| *has_dispatch) {
            return true;
        }
        visited.push(name);
        let found = bodies.into_iter().any(|(bs, b, _)| {
            block_expr_matches(
                tokens,
                bs,
                b,
                visited,
                depth + 1,
                rhs_has_role_or_str_dispatch,
            )
        });
        visited.pop();
        return found;
    }
    false
}

pub(crate) fn extract_call_name(rhs: &[Tok]) -> Option<&str> {
    if rhs.len() < 3 || !rhs.last()?.is_punct(')') {
        return None;
    }
    let open = find_matching_back(rhs, rhs.len() - 1, '(', ')')?;
    let mut name_end = open;
    if name_end >= 3 && rhs[name_end - 1].is_punct('>') {
        let lt = find_matching_back(rhs, name_end - 1, '<', '>')?;
        if lt >= 1 && rhs[lt - 1].kind == TokKind::ColonColon {
            name_end = lt - 1;
        } else {
            return None;
        }
    }
    let name_idx = name_end.checked_sub(1)?;
    let name = rhs[name_idx].as_ident()?;
    if is_ignored_call_name(name) {
        return None;
    }
    if name_idx == 0 {
        return Some(name);
    }
    if rhs[name_idx - 1].kind == TokKind::ColonColon {
        let prefix = &rhs[..name_idx - 1];
        if prefix.is_empty()
            || !prefix
                .iter()
                .all(|t| t.as_ident().is_some() || t.kind == TokKind::ColonColon)
        {
            return None;
        }
        if prefix[0].as_ident().is_some_and(is_std_type_or_mod) {
            return None;
        }
        return Some(name);
    }
    if rhs[name_idx - 1].is_punct('.') && !has_top_level_binop(&rhs[..name_idx - 1]) {
        return Some(name);
    }
    None
}

pub(crate) fn find_matching_back(
    tokens: &[Tok],
    close_idx: usize,
    open: char,
    close: char,
) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = close_idx + 1;
    while i > 0 {
        i -= 1;
        if tokens[i].is_punct(close) {
            depth += 1;
        } else if tokens[i].is_punct(open) {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn has_top_level_binop(slice: &[Tok]) -> bool {
    let mut depth = 0usize;
    for tok in slice {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => depth = depth.saturating_sub(1),
            TokKind::EqEq | TokKind::NotEq | TokKind::FatArrow if depth == 0 => return true,
            TokKind::Punct('+' | '-' | '*' | '/' | '=' | '<' | '>' | '|' | ',') if depth == 0 => {
                return true;
            }
            _ => {}
        }
    }
    false
}

pub(crate) fn resolve_local_fn_bodies<'a>(
    tokens: &'a [Tok],
    name: &str,
) -> Vec<(usize, &'a [Tok], bool)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_ident("fn")
            && tokens.get(i + 1).and_then(Tok::as_ident) == Some(name)
            && let Some((po, pc)) = find_fn_params(tokens, i + 1)
            && let Some(bo) = find_top_level_punct(tokens, pc + 1, '{', &[(';')])
            && let Some(bc) = find_matching(tokens, bo, '{', '}')
        {
            let body = &tokens[bo + 1..bc];
            let has_dispatch =
                params_have_role(&tokens[po + 1..pc]) || slice_has_str_dispatch(body);
            out.push((bo + 1, body, has_dispatch));
        }
        i += 1;
    }
    out
}

fn is_std_type_or_mod(name: &str) -> bool {
    matches!(
        name,
        "std"
            | "core"
            | "alloc"
            | "String"
            | "OsString"
            | "Option"
            | "Result"
            | "Vec"
            | "Box"
            | "Arc"
            | "Rc"
            | "Cow"
            | "Path"
            | "PathBuf"
            | "Env"
            | "Command"
    )
}

fn is_ignored_call_name(name: &str) -> bool {
    matches!(
        name,
        "Some"
            | "Ok"
            | "Err"
            | "None"
            | "from"
            | "try_from"
            | "from_str"
            | "parse"
            | "parse_effort"
            | "parse_model"
            | "parse_engine"
            | "validate"
            | "normalize"
            | "deserialize"
            | "default"
            | "new"
            | "get"
            | "remove"
            | "insert"
            | "find"
            | "filter"
            | "map"
            | "and_then"
            | "or"
            | "or_else"
            | "ok"
            | "ok_or"
            | "ok_or_else"
            | "unwrap"
            | "unwrap_or"
            | "unwrap_or_else"
            | "unwrap_or_default"
            | "expect"
            | "cloned"
            | "copied"
            | "clone"
            | "as_deref"
            | "as_ref"
            | "as_str"
            | "into"
            | "to_owned"
            | "to_string"
            | "trim"
            | "to_lowercase"
            | "to_ascii_lowercase"
            | "to_uppercase"
            | "split"
            | "strip_prefix"
            | "strip_suffix"
            | "replace"
            | "join"
            | "collect"
            | "next"
            | "first"
            | "last"
            | "read"
            | "load"
            | "open"
            | "var"
            | "var_os"
            | "env"
            | "arg"
            | "args"
            | "fmt"
            | "write"
    )
}
