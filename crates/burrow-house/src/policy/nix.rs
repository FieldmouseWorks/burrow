//! Nix source analyzer for `burrow-house role-policy`.
//!
//! Tracks enclosing attribute paths and `mkOption` scopes, rejecting hardcoded
//! effort/model/role-engine pins (including inside compound Nix expressions)
//! while allowing `default = null;`, `example = ...;`, `types.enum [...]`, and
//! runtime variable passthrough.

use std::sync::LazyLock;

use regex::Regex;

use super::nix_lex::{
    Tok, TokKind, find_matching, find_matching_let_in, find_top_level_semi, tokenize,
};
use crate::policy::{
    Finding, Kind, contains_model_id, is_engine_placeholder, is_value_placeholder,
};

#[derive(Clone, Debug)]
enum Scope {
    AttrPath(Vec<String>),
    MkOption(Vec<String>),
}

impl Scope {
    fn path(&self) -> &[String] {
        match self {
            Scope::AttrPath(p) | Scope::MkOption(p) => p,
        }
    }

    fn is_mk_option(&self) -> bool {
        matches!(self, Scope::MkOption(_))
    }
}

pub(crate) fn check_source(path: &str, content: &str) -> Vec<Finding> {
    let tokens = tokenize(content);
    let mut findings = Vec::new();
    check_all_model_ids(path, &tokens, &mut findings);
    walk_expr(
        path,
        &tokens,
        &Scope::AttrPath(Vec::new()),
        false,
        &[],
        &mut findings,
    );
    findings
}

fn check_all_model_ids(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
    for tok in tokens {
        match &tok.kind {
            TokKind::Str(s) => {
                if contains_model_id(s) {
                    out.push(Finding {
                        path: path.to_owned(),
                        line: tok.line,
                        kind: Kind::HardcodedModelId,
                        detail: "hardcoded model identifier in tracked Nix file".into(),
                    });
                }
            }
            TokKind::InterpStr(segs) => {
                for (line, seg) in segs {
                    if contains_model_id(seg) {
                        out.push(Finding {
                            path: path.to_owned(),
                            line: *line,
                            kind: Kind::HardcodedModelId,
                            detail: "hardcoded model identifier in tracked Nix file".into(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

fn walk_expr<'a>(
    path: &str,
    tokens: &'a [Tok],
    scope: &Scope,
    in_option_doc: bool,
    env: &[(&'a str, &'a [Tok])],
    out: &mut Vec<Finding>,
) {
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_ident("let")
            && let Some(in_idx) = find_matching_let_in(tokens, i + 1)
        {
            let let_body = &tokens[i + 1..in_idx];
            let mut next_env = env.to_vec();
            collect_let_bindings(let_body, &mut next_env);
            walk_bindings(path, let_body, &Scope::AttrPath(Vec::new()), &next_env, out);
            walk_expr(
                path,
                &tokens[in_idx + 1..],
                scope,
                in_option_doc,
                &next_env,
                out,
            );
            return;
        }
        if tokens[i].is_punct('(')
            && let Some(close) = find_matching(tokens, i, '(', ')')
        {
            walk_expr(path, &tokens[i + 1..close], scope, in_option_doc, env, out);
            i = close + 1;
            continue;
        }
        if tokens[i].is_punct('{')
            && let Some(close) = find_matching(tokens, i, '{', '}')
        {
            if is_lambda_params(tokens, close) {
                i = close + 1;
                continue;
            }
            walk_bindings(path, &tokens[i + 1..close], scope, env, out);
            i = close + 1;
            continue;
        }
        if !in_option_doc {
            check_string_flags(path, &tokens[i], out);
        }
        i += 1;
    }
}

fn walk_bindings<'a>(
    path: &str,
    body: &'a [Tok],
    scope: &Scope,
    env: &[(&'a str, &'a [Tok])],
    out: &mut Vec<Finding>,
) {
    let mut i = 0;
    while i < body.len() {
        if body[i].is_ident("inherit") {
            let Some(semi) = find_top_level_semi(body, i + 1) else {
                break;
            };
            // `inherit name1 name2;` (without `(source)`) brings outer `let`
            // bindings into this attrset under the same attribute names.
            if !body.get(i + 1).is_some_and(|t| t.is_punct('(')) {
                for idx in (i + 1)..semi {
                    if let Some(id) = body[idx].as_ident() {
                        check_binding(path, scope, &[id.to_owned()], &body[idx..=idx], env, out);
                    }
                }
            }
            i = semi + 1;
            continue;
        }
        let Some((attr_segs, eq_idx, _binding_line)) = parse_attrpath_eq(body, i) else {
            i += 1;
            continue;
        };
        let Some(semi) = find_top_level_semi(body, eq_idx + 1) else {
            break;
        };
        let rhs = &body[eq_idx + 1..semi];
        check_binding(path, scope, &attr_segs, rhs, env, out);
        i = semi + 1;
    }
}

fn parse_attrpath_eq(tokens: &[Tok], start: usize) -> Option<(Vec<String>, usize, usize)> {
    let mut segs = Vec::new();
    let mut i = start;
    let line = tokens.get(start)?.line;
    loop {
        let tok = tokens.get(i)?;
        if let Some(id) = tok.as_ident() {
            segs.push(id.to_owned());
        } else {
            let s = tok.as_plain_str()?;
            segs.push(s.to_owned());
        }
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

fn check_binding<'a>(
    path: &str,
    scope: &Scope,
    attr_segs: &[String],
    rhs: &'a [Tok],
    env: &[(&'a str, &'a [Tok])],
    out: &mut Vec<Finding>,
) {
    let mut full_path = scope.path().to_vec();
    full_path.extend(attr_segs.iter().cloned());
    let leaf = attr_segs.last().map(String::as_str).unwrap_or_default();
    let unwrapped = unwrap_nix_wrappers(rhs);

    if let Some(opt_body) = unwrap_mk_option(unwrapped) {
        walk_bindings(path, opt_body, &Scope::MkOption(full_path), env, out);
        return;
    }

    if is_scalar_policy_target(scope, &full_path, leaf) {
        let mut values = Vec::new();
        let mut visited = Vec::new();
        collect_rhs_string_values(unwrapped, env, &mut visited, 0, &mut values);
        for (str_line, val) in values {
            check_string_assignment(path, scope, &full_path, leaf, str_line, &val, out);
        }
    }

    let in_option_doc =
        scope.is_mk_option() && matches!(leaf, "description" | "example" | "defaultText" | "type");
    let next_scope = if scope.is_mk_option() {
        scope.clone()
    } else {
        Scope::AttrPath(full_path)
    };
    walk_expr(path, rhs, &next_scope, in_option_doc, env, out);
}

fn is_scalar_policy_target(scope: &Scope, full_path: &[String], leaf: &str) -> bool {
    if scope.is_mk_option() {
        if leaf != "default" {
            return false;
        }
        let opt_leaf = scope.path().last().map(String::as_str).unwrap_or_default();
        return is_effort_attr(opt_leaf)
            || is_default_model_attr(opt_leaf)
            || (opt_leaf == "model" && in_ai_context(scope.path()))
            || is_role_engine_path(scope.path());
    }
    is_effort_attr(leaf)
        || is_default_model_attr(leaf)
        || (leaf == "model" && in_ai_context(full_path))
        || is_role_engine_path(full_path)
}

fn check_string_assignment(
    path: &str,
    scope: &Scope,
    full_path: &[String],
    leaf: &str,
    line: usize,
    val: &str,
    out: &mut Vec<Finding>,
) {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return;
    }

    if scope.is_mk_option() {
        if leaf != "default" {
            return;
        }
        let opt_leaf = scope.path().last().map(String::as_str).unwrap_or_default();
        if is_effort_attr(opt_leaf) && !is_value_placeholder(trimmed) {
            out.push(Finding {
                path: path.to_owned(),
                line,
                kind: Kind::HardcodedEffortPin,
                detail: format!(
                    "Nix option `{}` declares hardcoded non-null effort default {trimmed:?}",
                    scope.path().join(".")
                ),
            });
        } else if (is_default_model_attr(opt_leaf)
            || (opt_leaf == "model" && in_ai_context(scope.path())))
            && !is_value_placeholder(trimmed)
        {
            out.push(Finding {
                path: path.to_owned(),
                line,
                kind: Kind::HardcodedModelPin,
                detail: format!(
                    "Nix option `{}` declares hardcoded non-null model default {trimmed:?}",
                    scope.path().join(".")
                ),
            });
        } else if is_role_engine_path(scope.path()) && !is_engine_placeholder(trimmed) {
            out.push(Finding {
                path: path.to_owned(),
                line,
                kind: Kind::RoleEngineOverride,
                detail: format!(
                    "Nix option `{}` declares hardcoded non-null role engine default {trimmed:?}",
                    scope.path().join(".")
                ),
            });
        }
        return;
    }

    if is_effort_attr(leaf) && !is_value_placeholder(trimmed) {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::HardcodedEffortPin,
            detail: format!(
                "tracked Nix setting `{}` pins effort to {trimmed:?}; configure via live role settings",
                full_path.join(".")
            ),
        });
    } else if (is_default_model_attr(leaf) || (leaf == "model" && in_ai_context(full_path)))
        && !is_value_placeholder(trimmed)
    {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::HardcodedModelPin,
            detail: format!(
                "tracked Nix setting `{}` pins model to {trimmed:?}; configure via live role settings",
                full_path.join(".")
            ),
        });
    } else if is_role_engine_path(full_path) && !is_engine_placeholder(trimmed) {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::RoleEngineOverride,
            detail: format!(
                "tracked Nix setting `{}` pins role engine to {trimmed:?}; configure via live role settings",
                full_path.join(".")
            ),
        });
    }
}

/// Extract all plain string literal values that a Nix scalar RHS expression
/// can evaluate to (handling `if ... then ... else ...`, `let ... in ...`,
/// `lib.mkIf`/`mkDefault`/`mkForce`/`mkOverride`/`mkOrder`/`optionalString`,
/// `mkMerge`, parenthesized expressions, and `or` fallbacks).
fn collect_rhs_string_values<'a>(
    expr: &'a [Tok],
    env: &[(&'a str, &'a [Tok])],
    visited: &mut Vec<&'a str>,
    depth: usize,
    out: &mut Vec<(usize, String)>,
) {
    if depth > 16 || expr.is_empty() {
        return;
    }
    let expr = unwrap_nix_wrappers(expr);
    if expr.is_empty() {
        return;
    }

    if expr.len() == 1 {
        if let Some(s) = expr[0].as_plain_str() {
            out.push((expr[0].line, s.to_owned()));
        } else if let Some(id) = expr[0].as_ident()
            && !visited.contains(&id)
            && let Some((_, bound)) = env.iter().rev().find(|(k, _)| *k == id)
        {
            visited.push(id);
            collect_rhs_string_values(bound, env, visited, depth + 1, out);
            visited.pop();
        }
        return;
    }

    // Dotted selection into a `let`-bound attrset (`choices.effort` / `a.b.c`).
    if let Some((root_id, attrs)) = parse_dotted_select(expr)
        && !visited.contains(&root_id)
        && let Some((_, bound)) = env.iter().rev().find(|(k, _)| *k == root_id)
        && let Some(selected) = lookup_attrset_path(bound, &attrs)
    {
        visited.push(root_id);
        collect_rhs_string_values(selected, env, visited, depth + 1, out);
        visited.pop();
        return;
    }

    // `if <cond> then <then_expr> else <else_expr>`
    if expr[0].is_ident("if")
        && let Some((then_idx, else_idx)) = find_if_then_else(expr)
    {
        collect_rhs_string_values(&expr[then_idx + 1..else_idx], env, visited, depth + 1, out);
        collect_rhs_string_values(&expr[else_idx + 1..], env, visited, depth + 1, out);
        return;
    }

    // `let <bindings> in <body>`
    if expr[0].is_ident("let")
        && let Some(in_idx) = find_matching_let_in(expr, 1)
    {
        let mut local_env = env.to_vec();
        collect_let_bindings(&expr[1..in_idx], &mut local_env);
        collect_rhs_string_values(&expr[in_idx + 1..], &local_env, visited, depth + 1, out);
        return;
    }

    // `lib.mkIf <cond> <val>` / `lib.optionalString <cond> <val>`
    if let Some(after_cond) = strip_cond_wrapper(expr, &["mkIf", "optionalString"]) {
        collect_rhs_string_values(after_cond, env, visited, depth + 1, out);
        return;
    }

    // `lib.mkMerge [ <item1> <item2> ... ]`
    if let Some(after) = strip_call_prefix(expr, &["mkMerge"])
        && after.first().is_some_and(|t| t.is_punct('['))
        && let Some(close) = find_matching(after, 0, '[', ']')
    {
        for item in split_nix_list_items(&after[1..close]) {
            collect_rhs_string_values(item, env, visited, depth + 1, out);
        }
        return;
    }

    // Nix attribute fallback `<expr> or <fallback>`
    if let Some(or_idx) = find_top_level_ident(expr, "or") {
        collect_rhs_string_values(&expr[..or_idx], env, visited, depth + 1, out);
        collect_rhs_string_values(&expr[or_idx + 1..], env, visited, depth + 1, out);
    }
}

fn parse_dotted_select(expr: &[Tok]) -> Option<(&str, Vec<&str>)> {
    if expr.len() < 3 || expr.len().is_multiple_of(2) {
        return None;
    }
    let root = expr[0].as_ident()?;
    let mut attrs = Vec::new();
    let mut i = 1;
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
    Some((root, attrs))
}

fn lookup_attrset_path<'a>(mut expr: &'a [Tok], attrs: &[&str]) -> Option<&'a [Tok]> {
    for target in attrs {
        expr = unwrap_nix_wrappers(expr);
        if expr.first().is_some_and(|t| t.is_ident("rec")) {
            expr = &expr[1..];
        }
        if !expr.first().is_some_and(|t| t.is_punct('{'))
            || find_matching(expr, 0, '{', '}') != Some(expr.len() - 1)
        {
            return None;
        }
        let body = &expr[1..expr.len() - 1];
        let mut i = 0;
        let mut found = None;
        while i < body.len() {
            if body[i].is_ident("inherit") {
                let semi = find_top_level_semi(body, i + 1)?;
                i = semi + 1;
                continue;
            }
            let Some((segs, eq_idx, _)) = parse_attrpath_eq(body, i) else {
                i += 1;
                continue;
            };
            let semi = find_top_level_semi(body, eq_idx + 1)?;
            if segs.len() == 1 && segs[0] == *target {
                found = Some(&body[eq_idx + 1..semi]);
                break;
            }
            i = semi + 1;
        }
        expr = found?;
    }
    Some(expr)
}

fn collect_let_bindings<'a>(body: &'a [Tok], env: &mut Vec<(&'a str, &'a [Tok])>) {
    let mut i = 0;
    while i < body.len() {
        if body[i].is_ident("inherit") {
            match find_top_level_semi(body, i + 1) {
                Some(semi) => i = semi + 1,
                None => break,
            }
            continue;
        }
        if let Some(name) = body[i].as_ident()
            && body.get(i + 1).is_some_and(|t| t.is_punct('='))
            && let Some(semi) = find_top_level_semi(body, i + 2)
        {
            env.push((name, &body[i + 2..semi]));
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
    // Dotted identifier chain like `cfg.useLocal` or `config.burrow.claude.enable`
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

fn is_effort_attr(name: &str) -> bool {
    matches!(
        name,
        "effort"
            | "effortLevel"
            | "defaultEffort"
            | "default_effort"
            | "reasoningEffort"
            | "reasoning_effort"
            | "model_reasoning_effort"
            | "CLAUDE_CODE_EFFORT_LEVEL"
    )
}

fn is_default_model_attr(name: &str) -> bool {
    matches!(name, "defaultModel" | "default_model")
}

fn in_ai_context(path: &[String]) -> bool {
    path.iter().any(|seg| {
        matches!(
            seg.as_str(),
            "burrow"
                | "claude"
                | "codex"
                | "antigravity"
                | "engines"
                | "engine"
                | "plugin"
                | "plugins"
                | "reviewer"
                | "reviewers"
                | "judge"
                | "proj"
                | "autoland"
                | "extraSettings"
                | "managed"
                | "roles"
                | "models"
                | "routing"
        )
    })
}

fn is_role_engine_path(full_path: &[String]) -> bool {
    let Some(roles_pos) = full_path.iter().position(|s| s == "roles") else {
        return false;
    };
    if !in_ai_context(&full_path[..roles_pos]) {
        return false;
    }
    let tail = &full_path[roles_pos + 1..];
    tail.len() == 1 || (tail.len() >= 2 && tail.last().map(String::as_str) == Some("engine"))
}

fn unwrap_nix_wrappers(mut rhs: &[Tok]) -> &[Tok] {
    loop {
        if rhs.len() >= 2
            && rhs[0].is_punct('(')
            && find_matching(rhs, 0, '(', ')') == Some(rhs.len() - 1)
        {
            rhs = &rhs[1..rhs.len() - 1];
            continue;
        }
        if let Some(after) = strip_call_prefix(rhs, &["mkDefault", "mkForce"]) {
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

fn strip_call_prefix<'a>(rhs: &'a [Tok], names: &[&str]) -> Option<&'a [Tok]> {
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

fn unwrap_mk_option(rhs: &[Tok]) -> Option<&[Tok]> {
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

fn check_string_flags(path: &str, tok: &Tok, out: &mut Vec<Finding>) {
    static EFFORT_STR_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:--effort(?:=|\s+)|",
            r"model_reasoning_effort\s*=\s*\x22?|",
            r"CLAUDE_CODE_EFFORT_LEVEL\s*=\s*\x22?|",
            r"\x22effortLevel\x22\s*:\s*\x22)",
            r"([A-Za-z0-9._:@/-]+)",
        ))
        .expect("nix effort flag regex compiles")
    });
    static MODEL_STR_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"--model(?:=|\s+)([A-Za-z0-9._:@/-]+)").expect("nix model flag regex compiles")
    });

    let mut check = |line: usize, s: &str| {
        for cap in EFFORT_STR_RE.captures_iter(s) {
            if !is_value_placeholder(&cap[1]) {
                let offset = cap.get(0).map_or(0, |m| m.start());
                let cap_line = line + s[..offset].bytes().filter(|b| *b == b'\n').count();
                out.push(Finding {
                    path: path.to_owned(),
                    line: cap_line,
                    kind: Kind::HardcodedEffortPin,
                    detail: "hardcoded effort flag or config value inside Nix string".into(),
                });
            }
        }
        for cap in MODEL_STR_RE.captures_iter(s) {
            if !is_value_placeholder(&cap[1]) {
                let offset = cap.get(0).map_or(0, |m| m.start());
                let cap_line = line + s[..offset].bytes().filter(|b| *b == b'\n').count();
                out.push(Finding {
                    path: path.to_owned(),
                    line: cap_line,
                    kind: Kind::HardcodedModelPin,
                    detail: "hardcoded --model value inside Nix string".into(),
                });
            }
        }
    };

    match &tok.kind {
        TokKind::Str(s) => check(tok.line, s),
        TokKind::InterpStr(segs) => {
            for (line, seg) in segs {
                check(*line, seg);
            }
        }
        _ => {}
    }
}

fn is_lambda_params(tokens: &[Tok], close_brace: usize) -> bool {
    matches!(
        tokens.get(close_brace + 1),
        Some(t) if t.is_punct(':') || t.is_punct('@')
    )
}
