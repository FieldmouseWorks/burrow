//! Nix module source analyzer for `burrow-house authors-once`.

use std::collections::BTreeMap;

use super::{CANONICAL_FILE, CANONICAL_OPTION, Finding, Kind};
use crate::policy::nix_eval::{
    AttrSegment, Binding, collect_lambda_param_defaults, collect_let_bindings, format_attr_path,
    parse_attrpath_eq, unwrap_mk_option, unwrap_nix_wrappers,
};
use crate::policy::nix_lex::{
    InterpPart, Tok, TokKind, find_matching, find_matching_let_in, find_top_level_semi, tokenize,
};

struct State<'a> {
    path: &'a str,
    canonical_lines: Vec<usize>,
    seen_allowed_options: BTreeMap<String, usize>,
    out: Vec<Finding>,
}

pub(super) fn check_file(path: &str, content: &str) -> (Vec<Finding>, usize) {
    let tokens = tokenize(content);
    let mut state = State {
        path,
        canonical_lines: Vec::new(),
        seen_allowed_options: BTreeMap::new(),
        out: Vec::new(),
    };
    walk_expr(&mut state, &tokens, &[], false, &[]);
    (state.out, state.canonical_lines.len())
}

fn walk_expr<'a>(
    state: &mut State<'_>,
    tokens: &'a [Tok],
    attr_path: &[AttrSegment],
    in_option_doc: bool,
    env: &[(&'a str, Binding<'a>)],
) {
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_ident("let")
            && let Some(in_idx) = find_matching_let_in(tokens, i + 1)
        {
            let let_body = &tokens[i + 1..in_idx];
            let mut next_env = env.to_vec();
            collect_let_bindings(let_body, &mut next_env);
            walk_bindings(state, let_body, &[], true, &next_env);
            walk_expr(
                state,
                &tokens[in_idx + 1..],
                attr_path,
                in_option_doc,
                &next_env,
            );
            return;
        }
        if (tokens[i].is_ident("with") || tokens[i].is_ident("assert"))
            && let Some(semi) = find_top_level_semi(tokens, i + 1)
        {
            walk_expr(state, &tokens[i + 1..semi], attr_path, in_option_doc, env);
            walk_expr(state, &tokens[semi + 1..], attr_path, in_option_doc, env);
            return;
        }
        if tokens[i].is_punct('(')
            && let Some(close) = find_matching(tokens, i, '(', ')')
        {
            walk_expr(state, &tokens[i + 1..close], attr_path, in_option_doc, env);
            i = close + 1;
            continue;
        }
        if tokens[i].is_punct('[')
            && let Some(close) = find_matching(tokens, i, '[', ']')
        {
            walk_expr(state, &tokens[i + 1..close], attr_path, in_option_doc, env);
            i = close + 1;
            continue;
        }
        if tokens[i].is_punct('{')
            && let Some(close) = find_matching(tokens, i, '{', '}')
        {
            if is_lambda_params(tokens, close) {
                let mut next_env = env.to_vec();
                collect_lambda_param_defaults(&tokens[i + 1..close], &mut next_env);
                let mut after = close + 1;
                if tokens.get(after).is_some_and(|t| t.is_punct('@')) {
                    after += 2;
                }
                if tokens.get(after).is_some_and(|t| t.is_punct(':')) {
                    after += 1;
                }
                // A NixOS module lambda (e.g. inside `imports = [ ({ ... }: { options.burrow = ...; }) ]`)
                // starts a fresh top-level expression scope rather than inheriting `imports` as an attr path.
                let next_path = if attr_path.last().is_some_and(|s| s.is_str("imports")) {
                    &[][..]
                } else {
                    attr_path
                };
                walk_expr(state, &tokens[after..], next_path, in_option_doc, &next_env);
                return;
            }
            walk_bindings(state, &tokens[i + 1..close], attr_path, false, env);
            i = close + 1;
            continue;
        }
        if !in_option_doc {
            if let Some(next_i) = check_expr_at(state, tokens, i, env) {
                i = next_i;
                continue;
            }
            match &tokens[i].kind {
                TokKind::InterpStr(parts) => {
                    for part in parts {
                        if let InterpPart::Expr(_, inner) = part {
                            walk_expr(state, inner, attr_path, false, env);
                        }
                    }
                }
                TokKind::DynAttr(inner) => walk_expr(state, inner, attr_path, false, env),
                _ => {}
            }
        }
        i += 1;
    }
}

fn walk_bindings<'a>(
    state: &mut State<'_>,
    tokens: &'a [Tok],
    attr_path: &[AttrSegment],
    in_let: bool,
    env: &[(&'a str, Binding<'a>)],
) {
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_ident("inherit") {
            let Some(semi) = find_top_level_semi(tokens, i + 1) else {
                break;
            };
            check_inherit(state, &tokens[i..semi], attr_path, in_let, env);
            i = semi + 1;
            continue;
        }
        let Some((segs, eq_idx, line)) = parse_attrpath_eq(tokens, i, env) else {
            i += 1;
            continue;
        };
        let Some(semi) = find_top_level_semi(tokens, eq_idx + 1) else {
            break;
        };
        let rhs = &tokens[eq_idx + 1..semi];
        let full_path = if in_let {
            segs.clone()
        } else {
            let mut joined = attr_path.to_vec();
            joined.extend(segs.iter().cloned());
            joined
        };

        if !in_let && let Some(burrow_path) = options_burrow_subpath(&full_path) {
            if let Some(opt_body) = unwrap_mk_option_in_env(rhs, env, 0) {
                check_option_decl(state, burrow_path, opt_body, line, env);
                walk_mk_option_body(state, opt_body, env);
            } else if is_authors_option_leaf(burrow_path, rhs) {
                check_option_decl(state, burrow_path, rhs, line, env);
                walk_expr(state, rhs, &full_path, false, env);
            } else {
                check_attr_binding(state, attr_path, &full_path, rhs, line, env);
                walk_expr(state, rhs, &full_path, false, env);
            }
        } else {
            if !in_let {
                check_attr_binding(state, attr_path, &full_path, rhs, line, env);
            }
            walk_expr(state, rhs, &full_path, false, env);
        }
        i = semi + 1;
    }
}

fn walk_mk_option_body<'a>(
    state: &mut State<'_>,
    opt_body: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
) {
    let body = unwrap_nix_wrappers(opt_body);
    let Some(close) = body
        .first()
        .is_some_and(|t| t.is_punct('{'))
        .then(|| find_matching(body, 0, '{', '}'))
        .flatten()
    else {
        walk_expr(state, opt_body, &[], false, env);
        return;
    };
    let inside = &body[1..close];
    let mut i = 0;
    while i < inside.len() {
        let Some((segs, eq_idx, _)) = parse_attrpath_eq(inside, i, env) else {
            i += 1;
            continue;
        };
        let Some(semi) = find_top_level_semi(inside, eq_idx + 1) else {
            break;
        };
        let rhs = &inside[eq_idx + 1..semi];
        let is_doc = segs.len() == 1
            && matches!(
                segs[0].as_static(),
                Some("description" | "defaultText" | "example")
            );
        // Inside a `mkOption { ... }` body, attributes like `default = { ... }`
        // hold values rather than nested `options.burrow.*` declarations.
        walk_expr(state, rhs, &[], is_doc, env);
        i = semi + 1;
    }
}

fn check_option_decl<'a>(
    state: &mut State<'_>,
    burrow_path: &[AttrSegment],
    opt_body: &'a [Tok],
    line: usize,
    env: &[(&'a str, Binding<'a>)],
) {
    let option_name = format_attr_path(burrow_path);
    if option_name == CANONICAL_OPTION {
        if state.path == CANONICAL_FILE {
            if let Some(&first_line) = state.canonical_lines.first() {
                state.out.push(Finding {
                    path: state.path.to_owned(),
                    line,
                    kind: Kind::DuplicateOption,
                    detail: format!(
                        "repeated declaration of {CANONICAL_OPTION} in {CANONICAL_FILE} (first declared at line {first_line})"
                    ),
                });
            }
            state.canonical_lines.push(line);
        } else {
            state.out.push(Finding {
                path: state.path.to_owned(),
                line,
                kind: Kind::DuplicateOption,
                detail: format!(
                    "second declaration of {CANONICAL_OPTION}; only {CANONICAL_FILE} may declare it"
                ),
            });
        }
        return;
    }

    let last = burrow_path.last();
    let name_like_authors = last.is_some_and(|seg| {
        seg.as_static()
            .is_some_and(|s| s.to_ascii_lowercase().contains("authors"))
    });
    let uses_author_type = mk_option_type_imports_github_author(opt_body, env);
    if !(name_like_authors || uses_author_type) {
        return;
    }
    if is_allowed_non_door_option(state.path, &option_name) {
        if let Some(&first_line) = state.seen_allowed_options.get(&option_name) {
            state.out.push(Finding {
                path: state.path.to_owned(),
                line,
                kind: Kind::DuplicateOption,
                detail: format!(
                    "repeated declaration of {option_name} in {} (first declared at line {first_line})",
                    state.path
                ),
            });
        } else {
            state.seen_allowed_options.insert(option_name, line);
        }
        return;
    }
    let why = if name_like_authors {
        format!(
            "declares door-authors option {option_name}; every door must read {CANONICAL_OPTION}"
        )
    } else {
        format!(
            "declares github-author option {option_name}; every door must read {CANONICAL_OPTION}"
        )
    };
    state.out.push(Finding {
        path: state.path.to_owned(),
        line,
        kind: Kind::DuplicateOption,
        detail: why,
    });
}

fn check_attr_binding<'a>(
    state: &mut State<'_>,
    enclosing_path: &[AttrSegment],
    full_path: &[AttrSegment],
    rhs: &'a [Tok],
    line: usize,
    env: &[(&'a str, Binding<'a>)],
) {
    let Some(last) = full_path.last() else {
        return;
    };
    if !last.is_str("authors") {
        return;
    }
    if full_path.first().is_some_and(|s| s.is_str("options")) {
        return;
    }
    // Config assignments like `burrow.authors = ...` or `config.burrow.authors = ...`.
    let cfg_tail = strip_config_burrow_prefix(full_path);
    if let Some(tail) = cfg_tail {
        if tail.len() == 1 && tail[0].is_str("authors") {
            return;
        }
        let option_name = format!("burrow.{}", format_attr_path(tail));
        if !is_allowed_non_door_option(state.path, &option_name) {
            state.out.push(Finding {
                path: state.path.to_owned(),
                line,
                kind: Kind::DeletedOptionWrite,
                detail: format!(
                    "sets deleted per-door option {option_name}; set {CANONICAL_OPTION} instead"
                ),
            });
        }
        return;
    }

    if resolves_to_canonical_authors(rhs, env) {
        return;
    }
    if is_allowed_non_door_binding(state.path, enclosing_path) {
        return;
    }
    state.out.push(Finding {
        path: state.path.to_owned(),
        line,
        kind: Kind::NonCanonicalRead,
        detail: format!("binds `authors` from outside config.{CANONICAL_OPTION}"),
    });
}

fn check_inherit<'a>(
    state: &mut State<'_>,
    stmt: &'a [Tok],
    enclosing_path: &[AttrSegment],
    in_let: bool,
    env: &[(&'a str, Binding<'a>)],
) {
    let line = stmt[0].line;
    let rest = &stmt[1..];
    if rest.is_empty() {
        return;
    }
    if rest[0].is_punct('(')
        && let Some(close) = find_matching(rest, 0, '(', ')')
    {
        let src = &rest[1..close];
        let attrs = &rest[close + 1..];
        if !attrs.iter().any(tok_is_authors_attr) {
            return;
        }
        if let Some(resolved) = resolve_attr_chain(src, env, 0) {
            if resolved == ["config", "burrow"] {
                return;
            }
            if resolved.len() >= 2 && resolved[0] == "config" && resolved[1] == "burrow" {
                let mut option = resolved[1..].to_vec();
                option.push("authors".to_owned());
                let option_name = option.join(".");
                if in_let {
                    if is_allowed_non_door_read(state.path, &option_name) {
                        return;
                    }
                    state.out.push(Finding {
                        path: state.path.to_owned(),
                        line,
                        kind: Kind::NonCanonicalRead,
                        detail: format!(
                            "inherits `authors` from {option_name}; read config.{CANONICAL_OPTION}"
                        ),
                    });
                    return;
                }
                if is_allowed_non_door_inherit(state.path, enclosing_path, &option_name) {
                    return;
                }
                state.out.push(Finding {
                    path: state.path.to_owned(),
                    line,
                    kind: Kind::NonCanonicalRead,
                    detail: format!(
                        "inherits `authors` from {option_name}; read config.{CANONICAL_OPTION}"
                    ),
                });
                return;
            }
        }
        if !in_let {
            state.out.push(Finding {
                path: state.path.to_owned(),
                line,
                kind: Kind::NonCanonicalRead,
                detail: format!("inherits `authors` from outside config.{CANONICAL_OPTION}"),
            });
        }
        return;
    }

    // Bare `inherit authors;` inside an attrset.
    if !in_let && rest.iter().any(tok_is_authors_attr) {
        let resolved = resolve_ident_chain("authors", env, 0);
        if resolved.as_deref()
            == Some(
                &[
                    "config".to_owned(),
                    "burrow".to_owned(),
                    "authors".to_owned(),
                ][..],
            )
        {
            return;
        }
        state.out.push(Finding {
            path: state.path.to_owned(),
            line,
            kind: Kind::NonCanonicalRead,
            detail: format!("inherits bare `authors` not bound to config.{CANONICAL_OPTION}"),
        });
    }
}

fn check_expr_at<'a>(
    state: &mut State<'_>,
    tokens: &'a [Tok],
    i: usize,
    env: &[(&'a str, Binding<'a>)],
) -> Option<usize> {
    // Check `attrByPath [ "burrow" ... "authors" ]` or `lib.attrByPath [...]`.
    if let Some((list_open, list_close)) = match_attr_by_path_call(tokens, i) {
        check_attr_by_path(state, &tokens[list_open + 1..list_close], tokens[i].line);
        return Some(list_close + 1);
    }

    // Check dotted select chain `base.seg1.seg2...`.
    if tokens.get(i + 1).is_some_and(|t| t.is_punct('.'))
        && let Some((chain, end_idx)) = parse_dotted_chain(tokens, i)
        && chain.last().is_some_and(|s| s == "authors")
    {
        let resolved = resolve_chain_strings(&chain, env, 0);
        if resolved.len() > 3 && resolved[0] == "config" && resolved[1] == "burrow" {
            let option_name = resolved[1..].join(".");
            if !is_allowed_non_door_read(state.path, &option_name) {
                state.out.push(Finding {
                    path: state.path.to_owned(),
                    line: tokens[i].line,
                    kind: Kind::NonCanonicalRead,
                    detail: format!("reads {option_name}; read config.{CANONICAL_OPTION} instead"),
                });
            }
        }
        return Some(end_idx);
    }
    None
}

fn match_attr_by_path_call(tokens: &[Tok], i: usize) -> Option<(usize, usize)> {
    let list_idx = if tokens[i].is_ident("attrByPath") {
        i + 1
    } else if tokens[i].is_ident("lib")
        && tokens.get(i + 1).is_some_and(|t| t.is_punct('.'))
        && tokens.get(i + 2).is_some_and(|t| t.is_ident("attrByPath"))
    {
        i + 3
    } else {
        return None;
    };
    if !tokens.get(list_idx).is_some_and(|t| t.is_punct('[')) {
        return None;
    }
    let close = find_matching(tokens, list_idx, '[', ']')?;
    Some((list_idx, close))
}

fn check_attr_by_path(state: &mut State<'_>, list_tokens: &[Tok], line: usize) {
    let segs: Vec<&str> = list_tokens.iter().filter_map(Tok::as_plain_str).collect();
    if segs.len() > 2 && segs[0] == "burrow" && segs.last() == Some(&"authors") {
        let option_name = segs.join(".");
        if !is_allowed_non_door_read(state.path, &option_name) {
            state.out.push(Finding {
                path: state.path.to_owned(),
                line,
                kind: Kind::NonCanonicalRead,
                detail: format!(
                    "reads {option_name} via attrByPath; read config.{CANONICAL_OPTION} instead"
                ),
            });
        }
    }
}

fn mk_option_type_imports_github_author<'a>(
    opt_body: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
) -> bool {
    let body = unwrap_nix_wrappers(opt_body);
    let Some(close) = body
        .first()
        .is_some_and(|t| t.is_punct('{'))
        .then(|| find_matching(body, 0, '{', '}'))
        .flatten()
    else {
        return expr_imports_github_author(opt_body, env, 0);
    };
    let inside = &body[1..close];
    let mut i = 0;
    while i < inside.len() {
        let Some((segs, eq_idx, _)) = parse_attrpath_eq(inside, i, env) else {
            i += 1;
            continue;
        };
        let Some(semi) = find_top_level_semi(inside, eq_idx + 1) else {
            break;
        };
        if segs.len() == 1 && segs[0].is_str("type") {
            return expr_imports_github_author(&inside[eq_idx + 1..semi], env, 0);
        }
        i = semi + 1;
    }
    false
}

fn expr_imports_github_author<'a>(
    expr: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    depth: usize,
) -> bool {
    if depth > 8 {
        return false;
    }
    let mut i = 0;
    while i < expr.len() {
        if expr[i].is_ident("import")
            && let Some(arg) = expr.get(i + 1)
            && tok_is_github_author_path(arg)
        {
            return true;
        }
        if let Some(id) = expr[i].as_ident()
            && let Some((_, Binding::Expr(bound))) = env.iter().rev().find(|(k, _)| *k == id)
            && expr_imports_github_author(bound, env, depth + 1)
        {
            return true;
        }
        i += 1;
    }
    false
}

fn tok_is_github_author_path(tok: &Tok) -> bool {
    match &tok.kind {
        TokKind::Path(p) => p.ends_with("/github-author.nix") || p == "github-author.nix",
        TokKind::Str(s) => s.ends_with("/github-author.nix") || s == "github-author.nix",
        _ => false,
    }
}

fn tok_is_authors_attr(tok: &Tok) -> bool {
    tok.as_ident() == Some("authors") || tok.as_plain_str() == Some("authors")
}

fn resolves_to_canonical_authors<'a>(rhs: &'a [Tok], env: &[(&'a str, Binding<'a>)]) -> bool {
    let rhs = unwrap_nix_wrappers(rhs);
    resolve_attr_chain(rhs, env, 0).is_some_and(|chain| chain == ["config", "burrow", "authors"])
}

fn resolve_attr_chain<'a>(
    expr: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    depth: usize,
) -> Option<Vec<String>> {
    if depth > 8 || expr.is_empty() {
        return None;
    }
    let expr = unwrap_nix_wrappers(expr);
    if expr.len() == 1
        && let Some(id) = expr[0].as_ident()
    {
        return resolve_ident_chain(id, env, depth + 1);
    }
    let (chain, end_idx) = parse_dotted_chain(expr, 0)?;
    if end_idx != expr.len() {
        return None;
    }
    Some(resolve_chain_strings(&chain, env, depth + 1))
}

fn resolve_ident_chain<'a>(
    id: &str,
    env: &[(&'a str, Binding<'a>)],
    depth: usize,
) -> Option<Vec<String>> {
    if depth > 8 {
        return None;
    }
    match env.iter().rev().find(|(k, _)| *k == id).map(|(_, b)| *b) {
        Some(Binding::Expr(bound)) => resolve_attr_chain(bound, env, depth + 1),
        Some(Binding::Select { src, attr }) => {
            let mut base = resolve_attr_chain(src, env, depth + 1)?;
            base.push(attr.to_owned());
            Some(base)
        }
        Some(Binding::Opaque) | None => Some(vec![id.to_owned()]),
    }
}

fn resolve_chain_strings<'a>(
    chain: &[String],
    env: &[(&'a str, Binding<'a>)],
    depth: usize,
) -> Vec<String> {
    if depth > 8 || chain.is_empty() {
        return chain.to_vec();
    }
    if let Some(mut resolved_base) = resolve_ident_chain(&chain[0], env, depth + 1)
        && resolved_base.as_slice() != [chain[0].as_str()]
    {
        resolved_base.extend(chain[1..].iter().cloned());
        return resolved_base;
    }
    chain.to_vec()
}

fn parse_dotted_chain(tokens: &[Tok], start: usize) -> Option<(Vec<String>, usize)> {
    let first = tokens.get(start)?.as_ident()?.to_owned();
    let mut segs = vec![first];
    let mut i = start + 1;
    while tokens.get(i).is_some_and(|t| t.is_punct('.')) {
        let next = tokens.get(i + 1)?;
        let seg = next.as_ident().or_else(|| next.as_plain_str())?;
        segs.push(seg.to_owned());
        i += 2;
    }
    Some((segs, i))
}

fn unwrap_mk_option_in_env<'a>(
    rhs: &'a [Tok],
    env: &[(&'a str, Binding<'a>)],
    depth: usize,
) -> Option<&'a [Tok]> {
    if depth > 8 {
        return None;
    }
    if let Some(body) = unwrap_mk_option(rhs) {
        return Some(body);
    }
    let unwrapped = unwrap_nix_wrappers(rhs);
    if unwrapped.len() == 1
        && let Some(id) = unwrapped[0].as_ident()
        && let Some((_, Binding::Expr(bound))) = env.iter().rev().find(|(k, _)| *k == id)
    {
        return unwrap_mk_option_in_env(bound, env, depth + 1);
    }
    None
}

fn is_authors_option_leaf(burrow_path: &[AttrSegment], rhs: &[Tok]) -> bool {
    if format_attr_path(burrow_path) == CANONICAL_OPTION {
        return true;
    }
    let unwrapped = unwrap_nix_wrappers(rhs);
    let is_attrset = unwrapped.first().is_some_and(|t| t.is_punct('{'))
        && find_matching(unwrapped, 0, '{', '}') == Some(unwrapped.len() - 1);
    !is_attrset
        && burrow_path.last().is_some_and(|seg| {
            seg.as_static()
                .is_some_and(|s| s.to_ascii_lowercase().contains("authors"))
        })
}

fn options_burrow_subpath(path: &[AttrSegment]) -> Option<&[AttrSegment]> {
    let pos = path
        .windows(2)
        .position(|w| w[0].is_str("options") && w[1].is_str("burrow"))?;
    (path.len() >= pos + 3).then_some(&path[pos + 1..])
}

fn strip_config_burrow_prefix(path: &[AttrSegment]) -> Option<&[AttrSegment]> {
    if path.len() >= 2 && path[0].is_str("burrow") {
        Some(&path[1..])
    } else if path.len() >= 3 && path[0].is_str("config") && path[1].is_str("burrow") {
        Some(&path[2..])
    } else {
        None
    }
}

fn is_lambda_params(tokens: &[Tok], close: usize) -> bool {
    if tokens.get(close + 1).is_some_and(|t| t.is_punct(':')) {
        return true;
    }
    tokens.get(close + 1).is_some_and(|t| t.is_punct('@'))
        && tokens
            .get(close + 2)
            .is_some_and(|t| t.as_ident().is_some())
        && tokens.get(close + 3).is_some_and(|t| t.is_punct(':'))
}

fn is_allowed_non_door_option(file: &str, option: &str) -> bool {
    matches!(
        (file, option),
        // PR-author allowlist for auto-merging PRs (semantically distinct from issue door authors).
        ("modules/autoland.nix", "burrow.autoland.authors")
            // PR-author login list whose workflow runs count toward degradation keys.
            | ("modules/watchdog/degradations.nix", "burrow.watchdog.degradations.authors")
            // Owner subset authorized for engine plugin install/update/remove mutations.
            | ("modules/settings.nix", "burrow.settings.owners")
            // Ledger reviewer/bot accounts (not issue door authors).
            | ("modules/ledger.nix", "burrow.ledger.reviewers")
            | ("modules/ledger.nix", "burrow.ledger.reviewAuthors")
    )
}

fn is_allowed_non_door_read(file: &str, option: &str) -> bool {
    matches!(
        (file, option),
        ("modules/autoland.nix", "burrow.autoland.authors")
            | (
                "modules/watchdog/degradations.nix",
                "burrow.autoland.authors"
            )
            | (
                "modules/watchdog/degradations.nix",
                "burrow.watchdog.degradations.authors"
            )
    )
}

fn is_allowed_non_door_inherit(file: &str, enclosing: &[AttrSegment], option: &str) -> bool {
    file == "modules/watchdog/degradations.nix"
        && option == "burrow.watchdog.degradations.authors"
        && path_matches(enclosing, &["settings"])
}

fn is_allowed_non_door_binding(file: &str, enclosing: &[AttrSegment]) -> bool {
    (file == "modules/autoland.nix" && path_matches(enclosing, &["settings", "accounts"]))
        || (file == "modules/autoland/shadow.nix"
            && (path_matches(enclosing, &["review", "connector"])
                || path_matches(enclosing, &["review", "none"])
                || path_matches(enclosing, &["review", "machine"])))
}

fn path_matches(path: &[AttrSegment], want: &[&str]) -> bool {
    path.len() == want.len() && path.iter().zip(want).all(|(seg, w)| seg.is_str(w))
}
