//! Rust constant, effort/model assignment, and CLI/env pin checks for
//! `burrow-house role-policy`.

use std::sync::LazyLock;

use regex::Regex;

use super::rust::slice_contains_engine_fallback_value;
use super::rust_lex::{Tok, TokKind, find_matching, find_top_level_punct};
use crate::policy::{Finding, Kind, is_value_placeholder};

pub(crate) fn check_constants(path: &str, tokens: &[Tok], out: &mut Vec<Finding>) {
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
    if rhs.first().is_some_and(|t| t.is_ident("if")) {
        return if_branches_match(rhs, rhs_pins_effort);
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
        return rhs_pins_effort(&rhs[2..end]);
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
    rhs.len() >= 5
        && rhs[0].is_ident("String")
        && rhs[1].kind == TokKind::ColonColon
        && rhs[2].is_ident("from")
        && rhs[3].is_punct('(')
        && rhs[4].as_str().is_some_and(|s| !is_value_placeholder(s))
}

fn rhs_pins_some_model(rhs: &[Tok]) -> bool {
    let rhs = unwrap_closure(rhs);
    if rhs.first().is_some_and(|t| t.is_ident("if")) {
        return if_branches_match(rhs, rhs_pins_some_model);
    }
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
    if rhs.first().is_some_and(|t| t.is_ident("if")) {
        return if_branches_match(rhs, rhs_pins_model);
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
        return rhs_pins_model(&rhs[2..end]);
    }
    rhs.len() >= 5
        && rhs[0].is_ident("String")
        && rhs[1].kind == TokKind::ColonColon
        && rhs[2].is_ident("from")
        && rhs[3].is_punct('(')
        && rhs[4].as_str().is_some_and(|s| !is_value_placeholder(s))
}

fn if_branches_match(rhs: &[Tok], pred: fn(&[Tok]) -> bool) -> bool {
    let Some(open) = find_top_level_punct(rhs, 1, '{', &[(';')]) else {
        return false;
    };
    let Some(close) = find_matching(rhs, open, '{', '}') else {
        return false;
    };
    if pred(&rhs[open + 1..close]) {
        return true;
    }
    let after = close + 1;
    if rhs.get(after).is_some_and(|t| t.is_ident("else")) {
        if rhs.get(after + 1).is_some_and(|t| t.is_ident("if")) {
            return if_branches_match(&rhs[after + 1..], pred);
        }
        if rhs.get(after + 1).is_some_and(|t| t.is_punct('{'))
            && let Some(else_close) = find_matching(rhs, after + 1, '{', '}')
        {
            return pred(&rhs[after + 2..else_close]);
        }
    }
    false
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
    // Allow trailing `.into()` / `.to_owned()` / `.to_string()` on the flag literal.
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
    if tokens.get(after).is_some_and(|t| t.is_punct(',')) {
        return leading_str_literal(&tokens[after + 1..]);
    }
    if tokens.get(after).is_some_and(|t| t.is_punct(')'))
        && tokens.get(after + 1).is_some_and(|t| t.is_punct('.'))
        && tokens.get(after + 2).is_some_and(|t| t.is_ident("arg"))
        && tokens.get(after + 3).is_some_and(|t| t.is_punct('('))
    {
        return leading_str_literal(&tokens[after + 4..]);
    }
    None
}

fn leading_str_literal(slice: &[Tok]) -> Option<&str> {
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
    {
        return slice[4].as_str();
    }
    None
}
