//! Nix source analyzer for `burrow-house role-policy`.
//!
//! Tracks enclosing attribute paths and `mkOption` scopes, rejecting hardcoded
//! effort/model/role-engine pins while allowing `default = null;`,
//! `example = ...;`, `types.enum [...]`, and runtime variable passthrough.

use std::sync::LazyLock;

use regex::Regex;

use super::nix_lex::{
    Tok, TokKind, find_matching, find_matching_let_in, find_top_level_semi, tokenize,
};
use crate::policy::{
    Finding, Kind, contains_model_id, is_engine_placeholder, is_model_placeholder,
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

fn walk_expr(
    path: &str,
    tokens: &[Tok],
    scope: &Scope,
    in_option_doc: bool,
    out: &mut Vec<Finding>,
) {
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_ident("let")
            && let Some(in_idx) = find_matching_let_in(tokens, i + 1)
        {
            walk_bindings(
                path,
                &tokens[i + 1..in_idx],
                &Scope::AttrPath(Vec::new()),
                out,
            );
            i = in_idx + 1;
            continue;
        }
        if tokens[i].is_punct('{')
            && let Some(close) = find_matching(tokens, i, '{', '}')
        {
            if is_lambda_params(tokens, close) {
                i = close + 1;
                continue;
            }
            walk_bindings(path, &tokens[i + 1..close], scope, out);
            i = close + 1;
            continue;
        }
        if !in_option_doc {
            check_string_flags(path, &tokens[i], out);
        }
        i += 1;
    }
}

fn walk_bindings(path: &str, body: &[Tok], scope: &Scope, out: &mut Vec<Finding>) {
    let mut i = 0;
    while i < body.len() {
        if body[i].is_ident("inherit") {
            match find_top_level_semi(body, i + 1) {
                Some(semi) => i = semi + 1,
                None => break,
            }
            continue;
        }
        let Some((attr_segs, eq_idx, binding_line)) = parse_attrpath_eq(body, i) else {
            i += 1;
            continue;
        };
        let Some(semi) = find_top_level_semi(body, eq_idx + 1) else {
            break;
        };
        let rhs = &body[eq_idx + 1..semi];
        check_binding(path, scope, &attr_segs, binding_line, rhs, out);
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

fn check_binding(
    path: &str,
    scope: &Scope,
    attr_segs: &[String],
    line: usize,
    rhs: &[Tok],
    out: &mut Vec<Finding>,
) {
    let mut full_path = scope.path().to_vec();
    full_path.extend(attr_segs.iter().cloned());
    let leaf = attr_segs.last().map(String::as_str).unwrap_or_default();
    let unwrapped = unwrap_nix_wrappers(rhs);

    if let Some(opt_body) = unwrap_mk_option(unwrapped) {
        walk_bindings(path, opt_body, &Scope::MkOption(full_path), out);
        return;
    }

    if let Some(val) = single_plain_str(unwrapped) {
        check_string_assignment(path, scope, &full_path, leaf, line, val, out);
    }

    let in_option_doc =
        scope.is_mk_option() && matches!(leaf, "description" | "example" | "defaultText" | "type");
    let next_scope = if scope.is_mk_option() {
        scope.clone()
    } else {
        Scope::AttrPath(full_path)
    };
    walk_expr(path, rhs, &next_scope, in_option_doc, out);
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
        if is_effort_attr(opt_leaf) {
            out.push(Finding {
                path: path.to_owned(),
                line,
                kind: Kind::HardcodedEffortPin,
                detail: format!(
                    "Nix option `{}` declares hardcoded non-null effort default {trimmed:?}",
                    scope.path().join(".")
                ),
            });
        } else if is_default_model_attr(opt_leaf)
            || (opt_leaf == "model" && in_ai_context(scope.path()))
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
        } else if is_role_engine_assignment(scope.path(), trimmed) {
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

    if is_effort_attr(leaf) {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::HardcodedEffortPin,
            detail: format!(
                "tracked Nix setting `{}` pins effort to {trimmed:?}; configure via live role settings",
                full_path.join(".")
            ),
        });
    } else if is_default_model_attr(leaf) || (leaf == "model" && in_ai_context(full_path)) {
        out.push(Finding {
            path: path.to_owned(),
            line,
            kind: Kind::HardcodedModelPin,
            detail: format!(
                "tracked Nix setting `{}` pins model to {trimmed:?}; configure via live role settings",
                full_path.join(".")
            ),
        });
    } else if is_role_engine_assignment(full_path, trimmed) {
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

fn is_role_engine_assignment(full_path: &[String], val: &str) -> bool {
    if is_engine_placeholder(val) {
        return false;
    }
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

fn single_plain_str(rhs: &[Tok]) -> Option<&str> {
    if rhs.len() == 1 {
        rhs[0].as_plain_str()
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
            r"(low|medium|high|xhigh|max)\b",
        ))
        .expect("nix effort flag regex compiles")
    });
    static MODEL_STR_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"--model(?:=|\s+)([A-Za-z0-9._:@/-]+)").expect("nix model flag regex compiles")
    });

    let mut check = |line: usize, s: &str| {
        if EFFORT_STR_RE.is_match(s) {
            out.push(Finding {
                path: path.to_owned(),
                line,
                kind: Kind::HardcodedEffortPin,
                detail: "hardcoded effort flag or config value inside Nix string".into(),
            });
        }
        for cap in MODEL_STR_RE.captures_iter(s) {
            if !is_model_placeholder(&cap[1]) {
                out.push(Finding {
                    path: path.to_owned(),
                    line,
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
