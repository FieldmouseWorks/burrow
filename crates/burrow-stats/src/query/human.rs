//! Keep the comparison columns adjacent even in a terminal.
use std::io::{self, Write};

use serde_json::Value;

fn show(key: &str, value: &Value) -> String {
    match value {
        Value::Null => "—".into(),
        Value::String(s) if key == "sha" => s.chars().take(12).collect(),
        Value::String(s) => s.clone(),
        Value::Number(n) if key.ends_with("_at") => n
            .as_i64()
            .and_then(|n| jiff::Timestamp::from_millisecond(n).ok())
            .map_or_else(|| "—".into(), |t| t.to_string()),
        Value::Number(n) if n.is_f64() => format!("{:.2}", n.as_f64().unwrap())
            .trim_end_matches('0')
            .trim_end_matches('.')
            .into(),
        _ => value.to_string(),
    }
}

const LABELS: &[&str] = &[
    "side", "sha", "repo", "workflow", "job", "phase", "kind", "source", "scope", "slot",
];

fn table(out: &mut impl Write, rows: &[Value], metrics: &[&str]) -> io::Result<()> {
    let labels = LABELS.iter().filter(|k| rows[0].get(**k).is_some());
    let keys = labels.chain(metrics).copied().collect::<Vec<_>>();
    let mut lines = vec![
        keys.iter()
            .map(|k| k.trim_end_matches("_ms").replace("_pct", "%"))
            .collect::<Vec<_>>(),
    ];
    lines.extend(
        rows.iter()
            .map(|r| keys.iter().map(|k| show(k, &r[*k])).collect()),
    );
    let widths = (0..keys.len())
        .map(|i| lines.iter().map(|l| l[i].chars().count()).max().unwrap())
        .collect::<Vec<_>>();
    for line in lines {
        for (i, s) in line.iter().enumerate() {
            let width = widths[i];
            if LABELS.contains(&keys[i]) {
                write!(out, "  {s:<width$}")?;
            } else {
                write!(out, "  {s:>width$}")?;
            }
        }
        writeln!(out)?;
    }
    Ok(())
}

pub fn print(out: &mut impl Write, result: &Value) -> io::Result<()> {
    let time =
        |key: &str| jiff::Timestamp::from_millisecond(result[key].as_i64().unwrap()).unwrap();
    writeln!(
        out,
        "{} to {}   durations in ms   — means unobserved",
        time("since_ms"),
        time("until_ms")
    )?;
    for (name, value) in result.as_object().unwrap() {
        let Some(rows) = value.as_array() else {
            continue;
        };
        writeln!(out, "\n{name}")?;
        if rows.is_empty() {
            writeln!(out, "  No samples")?;
            continue;
        }
        let metrics: &[&str] = match name.as_str() {
            "workflows" | "jobs" => &[
                "runs",
                "attempts",
                "p50_ms",
                "p95_ms",
                "wait_p50_ms",
                "wait_p95_ms",
                "failure_pct",
                "rerun_pct",
                "flake_proxy_pct",
            ],
            "phases" => &[
                "samples",
                "p50_ms",
                "p95_ms",
                "max_ms",
                "errors",
                "mean_api_requests",
                "judged",
                "catch_pct",
            ],
            "commands" => &[
                "calls",
                "executed",
                "timeouts",
                "failed",
                "wait_p50_ms",
                "wait_p95_ms",
                "run_p50_ms",
                "run_p95_ms",
            ],
            "sources" => &["ok", "attempted_at", "success_at"],
            _ => &[],
        };
        if !metrics.is_empty() {
            table(out, rows, metrics)?;
            continue;
        }
        for item in rows {
            let mut used = 0;
            for k in LABELS {
                if let Some(v) = item.get(*k) {
                    let label = format!("  {k}={}", show(k, v));
                    write!(out, "{label}")?;
                    used += label.len();
                }
            }
            for (k, v) in item.as_object().unwrap() {
                if LABELS.contains(&k.as_str()) {
                    continue;
                }
                let field = format!("  {k}={}", show(k, v));
                if used + field.len() > 106 {
                    write!(out, "\n  ")?;
                    used = 2;
                }
                write!(out, "{field}")?;
                used += field.len();
            }
            writeln!(out)?;
        }
    }
    Ok(())
}
