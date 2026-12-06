//! Nix scalar expression and `let`/`inherit` binding evaluator for
//! `burrow-house role-policy`.
//!
//! Policy-target RHS evaluation is fail-closed: only `null`, clean dynamic
//! config/option/parameter references, NixOS module combinators (`mkDefault`,
//! `mkForce`, `mkOverride`, `mkOrder`, `mkIf`, `optionalString`, `mkMerge`),
//! transparent `toString`/`escapeShellArg` wrappers, clean `if`/`let`/`or`/
//! interpolation/concatenation expressions, and local `let`-bound lambdas whose
//! arguments and body are clean are accepted. Unresolved expressions and
//! arbitrary function calls (such as `builtins.concatStringsSep`, `with`,
//! `//`, or external calls) emit `PolicyValue::Unresolved` and fail closed.

use super::nix_lex::{
    InterpPart, Tok, TokKind, find_matching, find_matching_let_in, find_top_level_semi,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AttrSegment {
    Static(String),
    Dynamic,
}

impl AttrSegment {
    pub(crate) fn is_str(&self, s: &str) -> bool {
        matches!(self, AttrSegment::Static(v) if v == s)
    }

    pub(crate) fn as_static(&self) -> Option<&str> {
        match self {
            AttrSegment::Static(v) => Some(v.as_str()),
            AttrSegment::Dynamic => None,
        }
    }

    pub(crate) fn is_dynamic(&self) -> bool {
        matches!(self, AttrSegment::Dynamic)
    }

    pub(crate) fn display(&self) -> &str {
        match self {
            AttrSegment::Static(v) => v.as_str(),
            AttrSegment::Dynamic => "<dynamic>",
        }
    }
}

pub(crate) fn format_attr_path(path: &[AttrSegment]) -> String {
    path.iter()
        .map(AttrSegment::display)
        .collect::<Vec<_>>()
        .join(".")
}

pub(crate) fn parse_attrpath_eq(
    tokens: &[Tok],
    start: usize,
    env: &[(&str, Binding<'_>)],
) -> Option<(Vec<AttrSegment>, usize, usize)> {
    let mut segs = Vec::new();
    let mut i = start;
    let line = tokens.get(start)?.line;
    loop {
        let tok = tokens.get(i)?;
        let seg = match &tok.kind {
            TokKind::Ident(id) => AttrSegment::Static(id.clone()),
            TokKind::Str(s) => AttrSegment::Static(s.clone()),
            TokKind::DynAttr(inner) => resolve_static_attr_expr(inner, env)
                .map_or(AttrSegment::Dynamic, AttrSegment::Static),
            TokKind::InterpStr(parts) => resolve_static_interp_name(parts, env)
                .map_or(AttrSegment::Dynamic, AttrSegment::Static),
            _ => return None,
        };
        segs.push(seg);
        i += 1;
        if tokens.get(i).is_some_and(|t| t.is_punct('.')) {
            i += 1;
            continue;
        }
        if tokens.get(i).is_some_and(|t| t.is_punct('=')) {
            return Some((segs, i, line));
        }
        return None;
    }
}

fn resolve_static_attr_expr(expr: &[Tok], env: &[(&str, Binding<'_>)]) -> Option<String> {
    let mut visited = Vec::new();
    resolve_static_attr_expr_inner(expr, env, &mut visited, 0)
}

fn resolve_static_attr_expr_inner<'a>(
    expr: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    visited: &mut Vec<&'a str>,
    depth: usize,
) -> Option<String> {
    if depth > 8 || expr.is_empty() {
        return None;
    }
    let expr = unwrap_nix_wrappers(expr);
    if expr.len() == 1 {
        return match &expr[0].kind {
            TokKind::Str(s) => Some(s.clone()),
            TokKind::InterpStr(parts) => resolve_static_interp_name(parts, env),
            TokKind::Ident(id) => {
                let id = id.as_str();
                if visited.contains(&id) {
                    return None;
                }
                let (_, Binding::Expr(bound)) = env.iter().rev().find(|(k, _)| *k == id)? else {
                    return None;
                };
                visited.push(id);
                let res = resolve_static_attr_expr_inner(bound, env, visited, depth + 1);
                visited.pop();
                res
            }
            _ => None,
        };
    }
    if let Some(plus_idx) = find_top_level_punct(expr, '+') {
        let lhs = resolve_static_attr_expr_inner(&expr[..plus_idx], env, visited, depth + 1)?;
        let rhs = resolve_static_attr_expr_inner(&expr[plus_idx + 1..], env, visited, depth + 1)?;
        return Some(format!("{lhs}{rhs}"));
    }
    None
}

fn resolve_static_interp_name(parts: &[InterpPart], env: &[(&str, Binding<'_>)]) -> Option<String> {
    let mut out = String::new();
    for part in parts {
        match part {
            InterpPart::Literal(_, s) => out.push_str(s),
            InterpPart::Expr(_, inner) => {
                out.push_str(&resolve_static_attr_expr(inner, env)?);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Whether `expr` invokes a dynamic attrset-building function (`listToAttrs`,
/// `genAttrs`, `nameValuePair`).
pub(crate) fn is_attrset_builder_call(expr: &[Tok]) -> bool {
    let expr = unwrap_nix_wrappers(expr);
    strip_builtin_prefix(expr, &["listToAttrs"]).is_some()
        || strip_call_prefix(expr, &["listToAttrs", "genAttrs", "nameValuePair"]).is_some()
}

#[derive(Clone, Copy)]
pub(crate) enum Binding<'a> {
    Expr(&'a [Tok]),
    Select {
        src: &'a [Tok],
        attr: &'a str,
    },
    /// Lambda parameter: opaque runtime value shadowing outer `let` bindings.
    Opaque,
}

/// Result of evaluating a Nix scalar policy-target expression.
#[derive(Clone, Debug)]
pub(crate) enum PolicyValue {
    /// Concrete string value discovered at `line`.
    Literal(usize, String),
    /// Non-passthrough or unresolved expression (function call, `with`,
    /// attrset merge `//`, lambda application, etc.) that fails closed.
    Unresolved(usize),
}

/// Whether `expr` (after unwrapping module combinators) is a role submodule
/// attrset record `{ ... }` (or `mkMerge` of attrsets) rather than a scalar
/// engine value.
pub(crate) fn is_attrset_record_rhs(expr: &[Tok]) -> bool {
    let expr = unwrap_nix_wrappers(expr);
    if expr.is_empty() {
        return false;
    }
    if expr[0].is_punct('{') && find_matching(expr, 0, '{', '}') == Some(expr.len() - 1) {
        return true;
    }
    if expr[0].is_ident("rec")
        && expr.get(1).is_some_and(|t| t.is_punct('{'))
        && find_matching(expr, 1, '{', '}') == Some(expr.len() - 1)
    {
        return true;
    }
    if let Some(after_cond) = strip_cond_wrapper(expr, &["mkIf"]) {
        return is_attrset_record_rhs(after_cond);
    }
    if let Some(after) = strip_call_prefix(expr, &["mkMerge"])
        && after.first().is_some_and(|t| t.is_punct('['))
        && let Some(close) = find_matching(after, 0, '[', ']')
    {
        let items = split_nix_list_items(&after[1..close]);
        return !items.is_empty() && items.into_iter().all(is_attrset_record_rhs);
    }
    false
}

/// If `expr` is a single `let`-bound identifier that resolves to an attrset
/// record `{ ... }`, inspect its `"engine"` attribute and return `true`.
pub(crate) fn eval_role_record_ident<'a>(
    expr: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    visited: &mut Vec<(&'a str, Option<&'a str>)>,
    out: &mut Vec<PolicyValue>,
) -> bool {
    let expr = unwrap_nix_wrappers(expr);
    if expr.len() == 1
        && let Some(id) = expr[0].as_ident()
        && let Some((_, Binding::Expr(bound))) = env.iter().rev().find(|(k, _)| *k == id)
        && is_attrset_record_rhs(bound)
    {
        eval_selected_values(bound, &["engine"], env, visited, 1, out);
        return true;
    }
    false
}

/// Collect `param ? default` bindings from an attrset-lambda parameter header.
pub(crate) fn collect_lambda_param_defaults<'a>(
    inside: &'a [Tok],
    env: &mut Vec<(&'a str, Binding<'a>)>,
) {
    let mut depth = 0usize;
    let mut i = 0;
    while i < inside.len() {
        match inside[i].kind {
            TokKind::Punct('(' | '{' | '[') => {
                depth += 1;
                i += 1;
            }
            TokKind::Punct(')' | '}' | ']') => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            TokKind::Ident(ref name)
                if depth == 0 && inside.get(i + 1).is_some_and(|t| t.is_punct('?')) =>
            {
                let start = i + 2;
                let mut end = start;
                let mut d = 0usize;
                while end < inside.len() {
                    match inside[end].kind {
                        TokKind::Punct('(' | '{' | '[') => d += 1,
                        TokKind::Punct(')' | '}' | ']') => d = d.saturating_sub(1),
                        TokKind::Punct(',') if d == 0 => break,
                        _ => {}
                    }
                    end += 1;
                }
                if end > start {
                    env.push((name.as_str(), Binding::Expr(&inside[start..end])));
                }
                i = (end + 1).min(inside.len());
            }
            _ => i += 1,
        }
    }
}

/// Fail-closed evaluator for a Nix scalar policy-target RHS expression.
pub(crate) fn eval_policy_rhs<'a>(
    expr: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    visited: &mut Vec<(&'a str, Option<&'a str>)>,
    depth: usize,
    out: &mut Vec<PolicyValue>,
) {
    if expr.is_empty() {
        return;
    }
    if depth > 16 {
        out.push(PolicyValue::Unresolved(expr[0].line));
        return;
    }
    let expr = unwrap_nix_wrappers(expr);
    if expr.is_empty() {
        return;
    }

    if expr.len() == 1 {
        eval_single_token(&expr[0], env, visited, depth, out);
        return;
    }

    if let Some(plus_idx) = find_top_level_punct(expr, '+') {
        eval_concat_part(&expr[..plus_idx], env, visited, depth + 1, out);
        eval_concat_part(&expr[plus_idx + 1..], env, visited, depth + 1, out);
        return;
    }

    if let Some((base, attrs)) = parse_select_chain(expr) {
        eval_selected_values(base, &attrs, env, visited, depth + 1, out);
        return;
    }

    if expr[0].is_ident("if")
        && let Some((then_idx, else_idx)) = find_if_then_else(expr)
    {
        eval_policy_rhs(&expr[then_idx + 1..else_idx], env, visited, depth + 1, out);
        eval_policy_rhs(&expr[else_idx + 1..], env, visited, depth + 1, out);
        return;
    }

    if expr[0].is_ident("let")
        && let Some(in_idx) = find_matching_let_in(expr, 1)
    {
        let mut local_env = env.to_vec();
        collect_let_bindings(&expr[1..in_idx], &mut local_env);
        eval_policy_rhs(&expr[in_idx + 1..], &local_env, visited, depth + 1, out);
        return;
    }

    if let Some(after_cond) = strip_cond_wrapper(expr, &["mkIf", "optionalString"]) {
        eval_policy_rhs(after_cond, env, visited, depth + 1, out);
        return;
    }

    if let Some(after) = strip_call_prefix(expr, &["mkMerge"])
        && after.first().is_some_and(|t| t.is_punct('['))
        && let Some(close) = find_matching(after, 0, '[', ']')
    {
        for item in split_nix_list_items(&after[1..close]) {
            eval_policy_rhs(item, env, visited, depth + 1, out);
        }
        return;
    }

    if let Some(or_idx) = find_top_level_ident(expr, "or") {
        eval_policy_rhs(&expr[..or_idx], env, visited, depth + 1, out);
        eval_policy_rhs(&expr[or_idx + 1..], env, visited, depth + 1, out);
        return;
    }

    // Local `let`-bound helper lambda call (e.g. `resolveDefaultEffort { ... }`).
    if let Some(fn_name) = expr[0].as_ident()
        && !visited.contains(&(fn_name, None))
        && let Some((_, Binding::Expr(bound))) = env.iter().rev().find(|(k, _)| *k == fn_name)
        && let Some((params, body)) = parse_nix_lambda(bound)
    {
        visited.push((fn_name, None));
        eval_lambda_call_args(&expr[1..], env, visited, depth + 1, out);
        let mut fn_env = env.to_vec();
        for p in params {
            fn_env.push((p, Binding::Opaque));
        }
        eval_policy_rhs(body, &fn_env, visited, depth + 1, out);
        visited.pop();
        return;
    }

    // Fail closed on any unresolved expression (function applications such as
    // `builtins.concatStringsSep`, `lib.concatStrings`, `with`, inline lambda
    // applications `((x: x) "budget")`, attrset merges `//`, imports, etc.).
    out.push(PolicyValue::Unresolved(expr[0].line));
}

fn eval_single_token<'a>(
    tok: &'a Tok,
    env: &[(&'a str, Binding<'a>)],
    visited: &mut Vec<(&'a str, Option<&'a str>)>,
    depth: usize,
    out: &mut Vec<PolicyValue>,
) {
    match &tok.kind {
        TokKind::Str(s) => out.push(PolicyValue::Literal(tok.line, s.clone())),
        TokKind::InterpStr(parts) => {
            eval_interp_values(tok.line, parts, env, visited, depth, out);
        }
        TokKind::Ident(id) => {
            let id = id.as_str();
            if id == "null" {
                return;
            }
            if !visited.contains(&(id, None))
                && let Some((_, binding)) = env.iter().rev().find(|(k, _)| *k == id)
            {
                visited.push((id, None));
                match *binding {
                    Binding::Opaque => {}
                    Binding::Expr(bound) => {
                        eval_policy_rhs(bound, env, visited, depth + 1, out);
                    }
                    Binding::Select { src, attr } => {
                        eval_selected_values(src, &[attr], env, visited, depth + 1, out);
                    }
                }
                visited.pop();
            }
        }
        _ => out.push(PolicyValue::Unresolved(tok.line)),
    }
}

fn eval_concat_part<'a>(
    part: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    visited: &mut Vec<(&'a str, Option<&'a str>)>,
    depth: usize,
    out: &mut Vec<PolicyValue>,
) {
    let start_len = out.len();
    eval_policy_rhs(part, env, visited, depth, out);
    let mut i = start_len;
    while i < out.len() {
        if let PolicyValue::Literal(_, ref mut val) = out[i] {
            let cleaned = val.trim().trim_matches('-').to_owned();
            if cleaned.is_empty() {
                out.remove(i);
                continue;
            }
            *val = cleaned;
        }
        i += 1;
    }
}

fn eval_interp_values<'a>(
    line: usize,
    parts: &'a [InterpPart],
    env: &[(&'a str, Binding<'a>)],
    visited: &mut Vec<(&'a str, Option<&'a str>)>,
    depth: usize,
    out: &mut Vec<PolicyValue>,
) {
    let mut literal_buf = String::new();
    let mut first_lit_line = line;
    for part in parts {
        match part {
            InterpPart::Literal(seg_line, s) => {
                if literal_buf.is_empty() && !s.trim().is_empty() {
                    first_lit_line = *seg_line;
                }
                literal_buf.push_str(s);
            }
            InterpPart::Expr(_, inner) => {
                eval_policy_rhs(inner, env, visited, depth + 1, out);
            }
        }
    }
    let trimmed = literal_buf.trim().trim_matches('-');
    if !trimmed.is_empty() {
        out.push(PolicyValue::Literal(first_lit_line, trimmed.to_owned()));
    }
}

fn eval_lambda_call_args<'a>(
    args: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    visited: &mut Vec<(&'a str, Option<&'a str>)>,
    depth: usize,
    out: &mut Vec<PolicyValue>,
) {
    let args = unwrap_nix_wrappers(args);
    if args.is_empty() {
        return;
    }
    if args[0].is_punct('{') && find_matching(args, 0, '{', '}') == Some(args.len() - 1) {
        let body = &args[1..args.len() - 1];
        let mut i = 0;
        while i < body.len() {
            if body[i].is_ident("inherit") {
                let Some(semi) = find_top_level_semi(body, i + 1) else {
                    break;
                };
                let clause = &body[i + 1..semi];
                if clause.first().is_some_and(|t| t.is_punct('('))
                    && let Some(close) = find_matching(clause, 0, '(', ')')
                {
                    let src = &clause[1..close];
                    for tok in &clause[close + 1..] {
                        if let Some(name) = tok.as_ident().or_else(|| tok.as_plain_str()) {
                            eval_selected_values(src, &[name], env, visited, depth + 1, out);
                        }
                    }
                } else {
                    for idx in 0..clause.len() {
                        if clause[idx].as_ident().is_some() {
                            eval_policy_rhs(&clause[idx..=idx], env, visited, depth + 1, out);
                        }
                    }
                }
                i = semi + 1;
                continue;
            }
            let Some((_, eq_idx, _)) = parse_attrpath_eq(body, i, env) else {
                i += 1;
                continue;
            };
            let Some(semi) = find_top_level_semi(body, eq_idx + 1) else {
                break;
            };
            eval_policy_rhs(&body[eq_idx + 1..semi], env, visited, depth + 1, out);
            i = semi + 1;
        }
        return;
    }
    eval_policy_rhs(args, env, visited, depth + 1, out);
}

fn parse_nix_lambda(expr: &[Tok]) -> Option<(Vec<&str>, &[Tok])> {
    let expr = unwrap_nix_wrappers(expr);
    if expr.len() >= 3
        && let Some(p) = expr[0].as_ident()
        && expr[1].is_punct(':')
    {
        return Some((vec![p], &expr[2..]));
    }
    let (brace_open, mut params) = if expr.first().is_some_and(|t| t.is_punct('{')) {
        (0usize, Vec::new())
    } else if expr.len() >= 4
        && let Some(alias) = expr[0].as_ident()
        && expr[1].is_punct('@')
        && expr[2].is_punct('{')
    {
        (2usize, vec![alias])
    } else {
        return None;
    };
    let close = find_matching(expr, brace_open, '{', '}')?;
    collect_lambda_attr_params(&expr[brace_open + 1..close], &mut params);
    let mut after = close + 1;
    if expr.get(after).is_some_and(|t| t.is_punct('@'))
        && let Some(alias) = expr.get(after + 1).and_then(Tok::as_ident)
    {
        params.push(alias);
        after += 2;
    }
    if expr.get(after).is_some_and(|t| t.is_punct(':')) && after + 1 < expr.len() {
        return Some((params, &expr[after + 1..]));
    }
    None
}

fn collect_lambda_attr_params<'a>(inside: &'a [Tok], out: &mut Vec<&'a str>) {
    let mut depth = 0usize;
    let mut expect_name = true;
    for tok in inside {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => depth = depth.saturating_sub(1),
            TokKind::Punct(',') if depth == 0 => expect_name = true,
            TokKind::Ident(ref id) if depth == 0 && expect_name => {
                out.push(id.as_str());
                expect_name = false;
            }
            _ => {}
        }
    }
}

fn eval_selected_binding<'a>(
    binding: Binding<'a>,
    attrs: &[&'a str],
    env: &[(&'a str, Binding<'a>)],
    visited: &mut Vec<(&'a str, Option<&'a str>)>,
    depth: usize,
    out: &mut Vec<PolicyValue>,
) {
    match binding {
        Binding::Opaque => {}
        Binding::Expr(rhs) => {
            eval_selected_values(rhs, attrs, env, visited, depth + 1, out);
        }
        Binding::Select { src, attr } => {
            let mut next = vec![attr];
            next.extend_from_slice(attrs);
            eval_selected_values(src, &next, env, visited, depth + 1, out);
        }
    }
}

/// Evaluate `(src).attrs[0].attrs[1]...` and emit literals or fail-closed
/// `Unresolved` markers.
pub(crate) fn eval_selected_values<'a>(
    src: &'a [Tok],
    attrs: &[&'a str],
    env: &[(&'a str, Binding<'a>)],
    visited: &mut Vec<(&'a str, Option<&'a str>)>,
    depth: usize,
    out: &mut Vec<PolicyValue>,
) {
    if src.is_empty() {
        return;
    }
    if depth > 16 {
        out.push(PolicyValue::Unresolved(src[0].line));
        return;
    }
    let Some((&first_attr, _)) = attrs.split_first() else {
        eval_policy_rhs(src, env, visited, depth + 1, out);
        return;
    };
    let mut expr = unwrap_nix_wrappers(src);
    if expr.first().is_some_and(|t| t.is_ident("rec")) {
        expr = &expr[1..];
    }
    if expr.is_empty() {
        return;
    }

    if expr[0].is_punct('{') && find_matching(expr, 0, '{', '}') == Some(expr.len() - 1) {
        if let Some((binding, consumed)) = lookup_attr_in_body(&expr[1..expr.len() - 1], attrs) {
            eval_selected_binding(binding, &attrs[consumed..], env, visited, depth, out);
        }
        return;
    }

    if expr.len() == 1
        && let Some(id) = expr[0].as_ident()
    {
        if !visited.contains(&(id, Some(first_attr)))
            && let Some((_, binding)) = env.iter().rev().find(|(k, _)| *k == id)
        {
            visited.push((id, Some(first_attr)));
            eval_selected_binding(*binding, attrs, env, visited, depth, out);
            visited.pop();
        }
        return;
    }

    if let Some((base, mut prefix)) = parse_select_chain(expr) {
        prefix.extend_from_slice(attrs);
        eval_selected_values(base, &prefix, env, visited, depth + 1, out);
        return;
    }

    if expr[0].is_ident("if")
        && let Some((then_idx, else_idx)) = find_if_then_else(expr)
    {
        eval_selected_values(
            &expr[then_idx + 1..else_idx],
            attrs,
            env,
            visited,
            depth + 1,
            out,
        );
        eval_selected_values(&expr[else_idx + 1..], attrs, env, visited, depth + 1, out);
        return;
    }

    if expr[0].is_ident("let")
        && let Some(in_idx) = find_matching_let_in(expr, 1)
    {
        let mut local_env = env.to_vec();
        collect_let_bindings(&expr[1..in_idx], &mut local_env);
        eval_selected_values(
            &expr[in_idx + 1..],
            attrs,
            &local_env,
            visited,
            depth + 1,
            out,
        );
        return;
    }

    if let Some(after_cond) = strip_cond_wrapper(expr, &["mkIf"]) {
        eval_selected_values(after_cond, attrs, env, visited, depth + 1, out);
        return;
    }

    if let Some(or_idx) = find_top_level_ident(expr, "or") {
        eval_selected_values(&expr[..or_idx], attrs, env, visited, depth + 1, out);
        eval_selected_values(&expr[or_idx + 1..], attrs, env, visited, depth + 1, out);
        return;
    }

    // Fail closed on selections from unresolved expressions (e.g. `//` merges,
    // `builtins.listToAttrs`, function calls).
    out.push(PolicyValue::Unresolved(expr[0].line));
}

fn parse_select_chain(expr: &[Tok]) -> Option<(&[Tok], Vec<&str>)> {
    let first = expr.first()?;
    let (base, mut i) = if first.is_punct('(') {
        let close = find_matching(expr, 0, '(', ')')?;
        (&expr[..=close], close + 1)
    } else if first.is_punct('{') {
        let close = find_matching(expr, 0, '{', '}')?;
        (&expr[..=close], close + 1)
    } else if first.as_ident().is_some() {
        (&expr[..1], 1)
    } else {
        return None;
    };
    if i + 1 >= expr.len() || !(expr.len() - i).is_multiple_of(2) {
        return None;
    }
    let mut attrs = Vec::new();
    while i < expr.len() {
        if !expr[i].is_punct('.') {
            return None;
        }
        let seg = expr[i + 1]
            .as_ident()
            .or_else(|| expr[i + 1].as_plain_str())?;
        attrs.push(seg);
        i += 2;
    }
    Some((base, attrs))
}

fn lookup_attr_in_body<'a>(body: &'a [Tok], attrs: &[&'a str]) -> Option<(Binding<'a>, usize)> {
    let target = *attrs.first()?;
    let mut i = 0;
    while i < body.len() {
        if body[i].is_ident("inherit") {
            let semi = find_top_level_semi(body, i + 1)?;
            let clause = &body[i + 1..semi];
            if clause.first().is_some_and(|t| t.is_punct('('))
                && let Some(close) = find_matching(clause, 0, '(', ')')
            {
                let src = &clause[1..close];
                if clause[close + 1..]
                    .iter()
                    .any(|t| t.as_ident().or_else(|| t.as_plain_str()) == Some(target))
                {
                    return Some((Binding::Select { src, attr: target }, 1));
                }
            } else if let Some((pos, _)) = clause
                .iter()
                .enumerate()
                .find(|(_, t)| t.as_ident() == Some(target))
            {
                let offset = i + 1 + pos;
                return Some((Binding::Expr(&body[offset..=offset]), 1));
            }
            i = semi + 1;
            continue;
        }
        let Some((segs, eq_idx, _)) = parse_attrpath_eq(body, i, &[]) else {
            i += 1;
            continue;
        };
        let semi = find_top_level_semi(body, eq_idx + 1)?;
        if !segs.is_empty()
            && segs.len() <= attrs.len()
            && segs
                .iter()
                .zip(attrs.iter())
                .all(|(s, a)| s.as_static() == Some(*a))
        {
            return Some((Binding::Expr(&body[eq_idx + 1..semi]), segs.len()));
        }
        i = semi + 1;
    }
    None
}

pub(crate) fn collect_let_bindings<'a>(body: &'a [Tok], env: &mut Vec<(&'a str, Binding<'a>)>) {
    let mut i = 0;
    while i < body.len() {
        if body[i].is_ident("inherit") {
            let Some(semi) = find_top_level_semi(body, i + 1) else {
                break;
            };
            let clause = &body[i + 1..semi];
            if clause.first().is_some_and(|t| t.is_punct('('))
                && let Some(close) = find_matching(clause, 0, '(', ')')
            {
                let src = &clause[1..close];
                for tok in &clause[close + 1..] {
                    if let Some(name) = tok.as_ident().or_else(|| tok.as_plain_str()) {
                        env.push((name, Binding::Select { src, attr: name }));
                    }
                }
            }
            i = semi + 1;
            continue;
        }
        if let Some(name) = body[i].as_ident()
            && body.get(i + 1).is_some_and(|t| t.is_punct('='))
            && let Some(semi) = find_top_level_semi(body, i + 2)
        {
            env.push((name, Binding::Expr(&body[i + 2..semi])));
            i = semi + 1;
            continue;
        }
        i += 1;
    }
}

fn find_if_then_else(tokens: &[Tok]) -> Option<(usize, usize)> {
    let mut delim_depth = 0usize;
    let mut if_depth = 0usize;
    let mut then_idx = None;
    for (idx, tok) in tokens.iter().enumerate().skip(1) {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => delim_depth += 1,
            TokKind::Punct(')' | '}' | ']') => delim_depth = delim_depth.saturating_sub(1),
            TokKind::Ident(ref id) if delim_depth == 0 && id == "if" => if_depth += 1,
            TokKind::Ident(ref id) if delim_depth == 0 && id == "then" => {
                if if_depth == 0 && then_idx.is_none() {
                    then_idx = Some(idx);
                }
            }
            TokKind::Ident(ref id) if delim_depth == 0 && id == "else" => {
                if if_depth == 0 {
                    return then_idx.map(|t| (t, idx));
                }
                if_depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn strip_cond_wrapper<'a>(expr: &'a [Tok], names: &[&str]) -> Option<&'a [Tok]> {
    let rest = strip_call_prefix(expr, names)?;
    let after_cond = skip_one_nix_atom(rest)?;
    (!after_cond.is_empty()).then_some(after_cond)
}

fn skip_one_nix_atom(tokens: &[Tok]) -> Option<&[Tok]> {
    let first = tokens.first()?;
    if first.is_punct('(') {
        let close = find_matching(tokens, 0, '(', ')')?;
        return Some(&tokens[close + 1..]);
    }
    if first.as_ident().is_some() {
        let mut i = 1;
        while i + 1 < tokens.len()
            && tokens[i].is_punct('.')
            && (tokens[i + 1].as_ident().is_some() || tokens[i + 1].as_plain_str().is_some())
        {
            i += 2;
        }
        return Some(&tokens[i..]);
    }
    None
}

fn split_nix_list_items(tokens: &[Tok]) -> Vec<&[Tok]> {
    let mut items = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_punct('(')
            && let Some(close) = find_matching(tokens, i, '(', ')')
        {
            items.push(&tokens[i..=close]);
            i = close + 1;
        } else if tokens[i].is_punct('{')
            && let Some(close) = find_matching(tokens, i, '{', '}')
        {
            items.push(&tokens[i..=close]);
            i = close + 1;
        } else {
            items.push(&tokens[i..=i]);
            i += 1;
        }
    }
    items
}

fn find_top_level_ident(tokens: &[Tok], target: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => depth = depth.saturating_sub(1),
            TokKind::Ident(ref id) if depth == 0 && id == target => return Some(idx),
            _ => {}
        }
    }
    None
}

fn find_top_level_punct(tokens: &[Tok], target: char) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokKind::Punct('(' | '{' | '[') => depth += 1,
            TokKind::Punct(')' | '}' | ']') => depth = depth.saturating_sub(1),
            TokKind::Punct(c) if depth == 0 && c == target => return Some(idx),
            _ => {}
        }
    }
    None
}

pub(crate) fn unwrap_nix_wrappers(mut rhs: &[Tok]) -> &[Tok] {
    loop {
        if rhs.len() >= 2
            && rhs[0].is_punct('(')
            && find_matching(rhs, 0, '(', ')') == Some(rhs.len() - 1)
        {
            rhs = &rhs[1..rhs.len() - 1];
            continue;
        }
        if let Some(after) = strip_call_prefix(rhs, &["mkDefault", "mkForce", "escapeShellArg"]) {
            rhs = after;
            continue;
        }
        if let Some(after) = strip_builtin_prefix(rhs, &["toString"]) {
            rhs = after;
            continue;
        }
        if let Some(after) = strip_call_prefix(rhs, &["mkOverride", "mkOrder"])
            && after.len() >= 2
            && matches!(after[0].kind, TokKind::Number(_))
        {
            rhs = &after[1..];
            continue;
        }
        return rhs;
    }
}

pub(crate) fn strip_call_prefix<'a>(rhs: &'a [Tok], names: &[&str]) -> Option<&'a [Tok]> {
    if rhs.len() >= 2 && rhs[0].as_ident().is_some_and(|id| names.contains(&id)) {
        return Some(&rhs[1..]);
    }
    if rhs.len() >= 4
        && rhs[0].is_ident("lib")
        && rhs[1].is_punct('.')
        && rhs[2].as_ident().is_some_and(|id| names.contains(&id))
    {
        return Some(&rhs[3..]);
    }
    None
}

fn strip_builtin_prefix<'a>(rhs: &'a [Tok], names: &[&str]) -> Option<&'a [Tok]> {
    if rhs.len() >= 2 && rhs[0].as_ident().is_some_and(|id| names.contains(&id)) {
        return Some(&rhs[1..]);
    }
    if rhs.len() >= 4
        && rhs[0].is_ident("builtins")
        && rhs[1].is_punct('.')
        && rhs[2].as_ident().is_some_and(|id| names.contains(&id))
    {
        return Some(&rhs[3..]);
    }
    None
}

pub(crate) fn unwrap_mk_option(rhs: &[Tok]) -> Option<&[Tok]> {
    let rest = strip_call_prefix(rhs, &["mkOption"])?;
    let rest = if rest.len() >= 2
        && rest[0].is_punct('(')
        && find_matching(rest, 0, '(', ')') == Some(rest.len() - 1)
    {
        &rest[1..rest.len() - 1]
    } else {
        rest
    };
    if rest.first().is_some_and(|t| t.is_punct('{'))
        && find_matching(rest, 0, '{', '}') == Some(rest.len() - 1)
    {
        Some(&rest[1..rest.len() - 1])
    } else {
        None
    }
}
