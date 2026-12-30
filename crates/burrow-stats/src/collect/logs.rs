//! Logs are untrusted observations, never evidence. Keep only a fixed metric
//! vocabulary. Never save a line, tree, error, URL, runner name or step text.
use std::collections::BTreeMap;

use burrow_github::Gh;
use burrow_stats::{DAY, Result, timestamp};
use rusqlite::{Connection, params};
use serde_json::Value;

pub fn wanted(job: &Value) -> bool {
    job["steps"].as_array().is_some_and(|steps| {
        steps.iter().any(|s| {
            if s["conclusion"] == "skipped" {
                return false;
            }
            matches!(
                s["name"].as_str(),
                Some(
                    "Plan and judge negative run"
                        | "Evaluate target PRs, publish statuses, and upsert bot comments"
                )
            ) || s["name"]
                .as_str()
                .is_some_and(|name| name.contains("judge-negative") || name.contains("cn gate"))
        })
    })
}

pub fn fetch(db: &mut Connection, gh: &Gh, repo: &str, job: i64) -> Result<()> {
    let raw = gh.job_log(repo, job).map_err(|e| e.why)?;
    let phases = parse(repo, &raw)?;
    let tx = db.transaction()?;
    for (seq, p) in phases.iter().enumerate() {
        tx.execute(
            "INSERT INTO phases VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                repo, job, seq, p.name, p.ms, p.verdict, p.pr, p.risk, p.requests
            ],
        )?;
    }
    tx.execute(
        "UPDATE jobs SET log_at=? WHERE repo=? AND job=?",
        params![phases.is_empty().then_some(-2), repo, job],
    )?;
    tx.commit()?;
    Ok(())
}

#[derive(Default, Debug)]
struct Phase {
    name: String,
    ms: i64,
    verdict: Option<String>,
    pr: Option<i64>,
    risk: Option<String>,
    requests: Option<i64>,
}

pub fn risk(value: &str) -> Option<String> {
    matches!(value, "R0" | "R1" | "R2").then(|| value.to_owned())
}

type Fields<'a> = BTreeMap<&'a str, &'a str>;

fn number(s: &str) -> Option<i64> {
    s.parse().ok().filter(|x| (0..=90 * DAY).contains(x))
}

fn gate(repo: &str, f: &Fields<'_>) -> Option<Phase> {
    if !f.get("repo")?.eq_ignore_ascii_case(repo) {
        return None;
    }
    let verdict = *f.get("verdict")?;
    if !matches!(
        verdict,
        "allow-auto"
            | "allow-approved"
            | "needs-human"
            | "blocked"
            | "stale-policy"
            | "moved"
            | "error"
    ) {
        return None;
    }
    Some(Phase {
        name: "gate".into(),
        ms: number(f.get("duration_ms")?)?,
        verdict: Some(verdict.into()),
        pr: Some(number(f.get("pr")?.strip_prefix('#')?)?),
        risk: risk(f.get("class")?),
        requests: f.get("api_requests").and_then(|n| number(n)),
    })
}

const INSPECTIONS: [&str; 7] = [
    "inspect-base",
    "inspect-negative",
    "inspect-head",
    "inspect-control",
    "inspect-removed-control",
    "inspect-restored-control",
    "inspect-restored-trial",
];

fn workspace_timings(
    out: &mut Vec<Phase>,
    inspect: &mut Vec<(&str, Fields<'_>)>,
    tree: &str,
    phase: &str,
) {
    for (i, (_, row)) in inspect.drain(..).filter(|(t, _)| *t == tree).enumerate() {
        for key in [
            "materialize_ms",
            "prod_build_ms",
            "clean_ws_ms",
            "test_inspect_ms",
            "doctest_list_ms",
            "total_ms",
        ] {
            if key == "materialize_ms" && i > 0 {
                continue;
            }
            if let Some(ms) = row.get(key).and_then(|s| number(s)) {
                out.push(Phase {
                    name: format!("{phase}.{key}"),
                    ms,
                    verdict: (row.get("ok") == Some(&"false")).then(|| "error".into()),
                    ..Phase::default()
                });
            }
        }
    }
}

fn parse(repo: &str, raw: &[u8]) -> Result<Vec<Phase>> {
    let mut out = Vec::new();
    let mut inspect = Vec::new();
    let mut trees = BTreeMap::new();
    let mut total = None;
    for bytes in raw.split(|b| *b == b'\n').filter(|s| s.len() <= 1024) {
        let Ok(line) = std::str::from_utf8(bytes) else {
            continue;
        };
        let Some((at, line)) = line.trim_start_matches('\u{feff}').split_once(' ') else {
            continue;
        };
        let Some((tag, body)) = line.split_once(' ') else {
            continue;
        };
        if !matches!(tag, "conary-inspect:" | "conary-judge:" | "conary-gate:")
            || timestamp(at).is_none()
        {
            continue;
        }
        let f: Fields<'_> = body
            .split_ascii_whitespace()
            .filter_map(|s| s.split_once('='))
            .collect();
        if out.len() + inspect.len() >= 1024 {
            return Err("too many timings".into());
        }
        if tag == "conary-gate:" {
            out.extend(gate(repo, &f));
            continue;
        }
        if tag == "conary-judge:"
            && let Some(&v @ ("pass" | "fail" | "none" | "error")) = f.get("verdict")
            && let Some(ms) = f.get("total_ms").and_then(|s| number(s))
        {
            total = Some(Phase {
                name: "judge".into(),
                ms,
                verdict: Some(v.into()),
                ..Phase::default()
            });
            continue;
        }
        let Some(&tree) = f
            .get("tree")
            .filter(|s| s.len() == 12 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            continue;
        };
        if tag == "conary-inspect:" {
            inspect.push((tree, f));
            continue;
        }
        let Some(&phase) = f.get("phase") else {
            continue;
        };
        let Some(ms) = f.get("duration_ms").and_then(|s| number(s)) else {
            continue;
        };
        let name = if INSPECTIONS.contains(&phase) {
            // Nested cargo tests emit their own conary-inspect lines. Pair
            // only workspaces belonging to this judge's actual tree.
            workspace_timings(&mut out, &mut inspect, tree, phase);
            trees.insert(tree, &phase["inspect-".len()..]);
            phase.to_owned()
        } else if matches!(phase, "run" | "build") {
            trees
                .get(tree)
                .map_or_else(|| phase.to_owned(), |label| format!("{phase}-{label}"))
        } else {
            continue;
        };
        out.push(Phase {
            name,
            ms,
            verdict: (f.get("ok") == Some(&"false")).then(|| "error".into()),
            ..Phase::default()
        });
    }
    out.extend(total);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_query_logs_for_conary_steps_when_steps_are_known() {
        assert!(!wanted(
            &json!({"name":"gate","steps":[{"name":"Unrelated deploy gate"}]})
        ));
        assert!(wanted(
            &json!({"name":"matrix / negative","steps":[{"name":"Plan and judge negative run"}]})
        ));
        assert!(!wanted(
            &json!({"name":"attest","steps":[{"name":"Plan and judge negative run","conclusion":"skipped"}]})
        ));
    }

    #[test]
    fn distinguish_a_runner_error_from_a_successful_negative_test() {
        let out = parse("team/app", b"2026-01-01T12:00:00Z conary-judge: phase=run tree=abcd0123abcd ok=true passed=false duration_ms=2
2026-01-01T12:00:01Z conary-judge: phase=run tree=abcd0123abcd ok=false duration_ms=3
2026-01-01T12:00:02Z conary-judge: verdict=error total_ms=5").unwrap();
        assert_eq!(out[0].verdict, None);
        assert_eq!(out[1].verdict.as_deref(), Some("error"));
        assert_eq!(out[2].verdict.as_deref(), Some("error"));
    }

    #[test]
    fn nested_fixture_timings_unrelated_repos_and_arbitrary_text_never_survive() {
        let data = b"2026-01-01T12:00:00.0000000Z echo conary-judge: verdict=pass total_ms=666
2026-01-01T12:00:00.0000001Z conary-inspect: tree=aaaaaaaaaaaa ws=0 ok=true materialize_ms=12345 test_inspect_ms=12345
2026-01-01T12:00:00.0000002Z conary-inspect: tree=bbbbbbbbbbbb ws=0 ok=true materialize_ms=12 test_inspect_ms=90
2026-01-01T12:00:00.0000003Z conary-inspect: tree=bbbbbbbbbbbb ws=1 ok=true materialize_ms=12 test_inspect_ms=40
2026-01-01T12:00:00.0000004Z conary-judge: phase=inspect-base tree=bbbbbbbbbbbb duration_ms=142 ok=true
2026-01-01T12:00:00.0000005Z conary-judge: phase=run tree=bbbbbbbbbbbb duration_ms=54 ok=true
2026-01-01T12:00:00.0000006Z conary-judge: phase=forbidden tree=bbbbbbbbbbbb duration_ms=15
2026-01-01T12:00:00.0000007Z conary-judge: verdict=fail total_ms=360
2026-01-01T12:00:00.0000008Z conary-gate: repo=a/b pr=#1 verdict=blocked class=R2 duration_ms=54 api_requests=17
2026-01-01T12:00:00.0000009Z conary-gate: repo=a/c pr=#2 verdict=allow-auto class=R0 duration_ms=555";
        let out = parse("A/B", data).unwrap();
        let timings: Vec<_> = out.iter().map(|p| (p.name.as_str(), p.ms)).collect();
        assert_eq!(
            timings,
            [
                ("inspect-base.materialize_ms", 12),
                ("inspect-base.test_inspect_ms", 90),
                ("inspect-base.test_inspect_ms", 40),
                ("inspect-base", 142),
                ("run-base", 54),
                ("gate", 54),
                ("judge", 360)
            ]
        );
        assert_eq!(out[5].risk.as_deref(), Some("R2"));
        assert_eq!(out[5].requests, Some(17));
        assert_eq!(out[6].verdict.as_deref(), Some("fail"));
    }
}
