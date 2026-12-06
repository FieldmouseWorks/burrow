//! Nix source analyzer for `burrow-house role-policy`.
//!
//! Tracks enclosing attribute paths, `mkOption` scopes, lexical `let`
//! environments (including sourced `inherit (src) ...;` bindings), and
//! interpolated string expressions, rejecting hardcoded effort/model/role-engine
//! pins while allowing `default = null;`, `example = ...;`, `types.enum [...]`,
//! and runtime variable passthrough.

use std::sync::LazyLock;

use regex::Regex;

use super::nix_eval::{
    Binding, PolicyValue, collect_let_bindings, eval_policy_rhs, eval_role_record_ident,
    eval_selected_values, is_attrset_record_rhs, parse_attrpath_eq, unwrap_mk_option,
    unwrap_nix_wrappers,
};
use super::nix_lex::{
    InterpPart, Tok, TokKind, find_matching, find_matching_let_in, find_top_level_semi, tokenize,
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
            TokKind::InterpStr(parts) => {
                for part in parts {
                    match part {
                        InterpPart::Literal(line, seg) => {
                            if contains_model_id(seg) {
                                out.push(Finding {
                                    path: path.to_owned(),
                                    line: *line,
                                    kind: Kind::HardcodedModelId,
                                    detail: "hardcoded model identifier in tracked Nix file".into(),
                                });
                            }
                        }
                        InterpPart::Expr(_, inner) => {
                            check_all_model_ids(path, inner, out);
                        }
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
    env: &[(&'a str, Binding<'a>)],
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
            check_string_flags(path, &tokens[i], env, out);
            if let TokKind::InterpStr(parts) = &tokens[i].kind {
                for part in parts {
                    if let InterpPart::Expr(_, inner) = part {
                        walk_expr(path, inner, &Scope::AttrPath(Vec::new()), false, env, out);
                    }
                }
            }
        }
        i += 1;
    }
}

fn walk_bindings<'a>(
    path: &str,
    body: &'a [Tok],
    scope: &Scope,
    env: &[(&'a str, Binding<'a>)],
    out: &mut Vec<Finding>,
) {
    let mut i = 0;
    while i < body.len() {
        if body[i].is_ident("inherit") {
            let Some(semi) = find_top_level_semi(body, i + 1) else {
                break;
            };
            check_inherit_in_attrset(path, scope, &body[i + 1..semi], env, out);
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

fn check_inherit_in_attrset<'a>(
    path: &str,
    scope: &Scope,
    clause: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    out: &mut Vec<Finding>,
) {
    if clause.first().is_some_and(|t| t.is_punct('('))
        && let Some(close) = find_matching(clause, 0, '(', ')')
    {
        let src = &clause[1..close];
        walk_expr(path, src, &Scope::AttrPath(Vec::new()), false, env, out);
        for tok in &clause[close + 1..] {
            let Some(name) = tok.as_ident().or_else(|| tok.as_plain_str()) else {
                continue;
            };
            let mut full_path = scope.path().to_vec();
            full_path.push(name.to_owned());
            if is_scalar_policy_target(scope, &full_path, name) {
                let mut values = Vec::new();
                let mut visited = Vec::new();
                eval_selected_values(src, &[name], env, &mut visited, 0, &mut values);
                for val in values {
                    check_policy_value(path, scope, &full_path, name, val, out);
                }
            }
        }
        return;
    }
    for idx in 0..clause.len() {
        if let Some(id) = clause[idx].as_ident() {
            check_binding(path, scope, &[id.to_owned()], &clause[idx..=idx], env, out);
        }
    }
}

fn check_binding<'a>(
    path: &str,
    scope: &Scope,
    attr_segs: &[String],
    rhs: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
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
        let skip_record = is_role_record_target(scope, &full_path)
            && (is_attrset_record_rhs(unwrapped)
                || eval_role_record_ident(unwrapped, env, &mut visited, &mut values));
        if !skip_record {
            eval_policy_rhs(unwrapped, env, &mut visited, 0, &mut values);
        }
        for val in values {
            check_policy_value(path, scope, &full_path, leaf, val, out);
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

fn is_role_record_target(scope: &Scope, full_path: &[String]) -> bool {
    if scope.is_mk_option() {
        return false;
    }
    let Some(roles_pos) = full_path.iter().position(|s| s == "roles") else {
        return false;
    };
    in_ai_context(&full_path[..roles_pos]) && full_path.len() == roles_pos + 2
}

fn check_policy_value(
    path: &str,
    scope: &Scope,
    full_path: &[String],
    leaf: &str,
    value: PolicyValue,
    out: &mut Vec<Finding>,
) {
    match value {
        PolicyValue::Literal(line, val) => {
            check_string_assignment(path, scope, full_path, leaf, line, &val, out);
        }
        PolicyValue::Unresolved(line) => {
            check_unresolved_assignment(path, scope, full_path, leaf, line, out);
        }
    }
}

fn check_unresolved_assignment(
    path: &str,
    scope: &Scope,
    full_path: &[String],
    leaf: &str,
    line: usize,
    out: &mut Vec<Finding>,
) {
    let target_path = if scope.is_mk_option() {
        scope.path()
    } else {
        full_path
    };
    let target_leaf = if scope.is_mk_option() {
        scope.path().last().map(String::as_str).unwrap_or_default()
    } else {
        leaf
    };
    let (kind, what) = if is_effort_attr(target_leaf) {
        (Kind::HardcodedEffortPin, "effort")
    } else if is_default_model_attr(target_leaf)
        || (target_leaf == "model" && in_ai_context(target_path))
    {
        (Kind::HardcodedModelPin, "model")
    } else if is_role_engine_path(target_path) {
        (Kind::RoleEngineOverride, "role engine")
    } else {
        return;
    };
    out.push(Finding {
        path: path.to_owned(),
        line,
        kind,
        detail: format!(
            "tracked Nix setting `{}` sets {what} via an unresolved/computed expression; pass null or a dynamic config option directly",
            target_path.join(".")
        ),
    });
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

fn check_string_flags<'a>(
    path: &str,
    tok: &'a Tok,
    env: &[(&'a str, Binding<'a>)],
    out: &mut Vec<Finding>,
) {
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
    static EFFORT_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:--effort(?:=|\s+)|",
            r"model_reasoning_effort\s*=\s*\x22?|",
            r"CLAUDE_CODE_EFFORT_LEVEL\s*=\s*\x22?|",
            r"\x22effortLevel\x22\s*:\s*\x22)$",
        ))
        .expect("nix effort prefix regex compiles")
    });
    static MODEL_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"--model(?:=|\s+)$").expect("nix model prefix regex compiles")
    });

    let check = |line: usize, s: &str, out: &mut Vec<Finding>| {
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
        TokKind::Str(s) => check(tok.line, s, out),
        TokKind::InterpStr(parts) => {
            for (idx, part) in parts.iter().enumerate() {
                let InterpPart::Literal(line, seg) = part else {
                    continue;
                };
                check(*line, seg, out);
                if let Some(InterpPart::Expr(_, inner)) = parts.get(idx + 1) {
                    check_interp_flag_expr(
                        path,
                        seg,
                        inner,
                        env,
                        &EFFORT_PREFIX_RE,
                        &MODEL_PREFIX_RE,
                        out,
                    );
                }
            }
        }
        _ => {}
    }
}

fn check_interp_flag_expr<'a>(
    path: &str,
    prefix_seg: &str,
    inner: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    effort_re: &Regex,
    model_re: &Regex,
    out: &mut Vec<Finding>,
) {
    let (kind, detail) = if effort_re.is_match(prefix_seg) {
        (
            Kind::HardcodedEffortPin,
            "hardcoded effort flag or config value inside Nix string",
        )
    } else if model_re.is_match(prefix_seg) {
        (
            Kind::HardcodedModelPin,
            "hardcoded --model value inside Nix string",
        )
    } else {
        return;
    };
    let mut vals = Vec::new();
    let mut visited = Vec::new();
    eval_policy_rhs(inner, env, &mut visited, 0, &mut vals);
    for val in vals {
        match val {
            PolicyValue::Literal(val_line, s) if !is_value_placeholder(&s) => {
                out.push(Finding {
                    path: path.to_owned(),
                    line: val_line,
                    kind,
                    detail: detail.into(),
                });
            }
            PolicyValue::Unresolved(val_line) => {
                out.push(Finding {
                    path: path.to_owned(),
                    line: val_line,
                    kind,
                    detail: detail.into(),
                });
            }
            _ => {}
        }
    }
}

fn is_lambda_params(tokens: &[Tok], close_brace: usize) -> bool {
    matches!(
        tokens.get(close_brace + 1),
        Some(t) if t.is_punct(':') || t.is_punct('@')
    )
}
