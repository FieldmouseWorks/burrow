//! CLI entrypoint for building `plan.shared_cold` derivations in the `plan`
//! job (`burrow-flake-check shared`) before any leg starts, and loading its
//! outcome JSON in `burrow-flake-check join`.
use super::*;
use crate::leg::{SharedBuildOutcome, SharedColdOptions, run_shared_cold};
use crate::result::{GateVerdict, write_file_creating_parents};
use std::time::Duration;

fn parse_u32_pos(raw: &str, name: &str) -> Result<u32> {
    let v = raw
        .trim()
        .parse::<u32>()
        .map_err(|_| err(format!("{name}: {raw:?} is not a positive integer")))?;
    if v == 0 {
        return Err(err(format!("{name} must be at least 1")));
    }
    Ok(v)
}

#[derive(Default)]
struct SharedCliFlags {
    plan: Option<PathBuf>,
    plan_digest: Option<String>,
    log: Option<PathBuf>,
    out: Option<PathBuf>,
    roots_dir: Option<PathBuf>,
    build_store: Option<String>,
    build_store_key: Option<String>,
    max_silent_time: Option<u32>,
    build_timeout: Option<u32>,
    run_timeout: Option<u32>,
}

fn parse_shared_flags(args: &[String]) -> Result<Option<SharedCliFlags>> {
    let mut f = SharedCliFlags::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next = |i: &mut usize| -> Result<String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| err(format!("{flag} requires a value")))
        };
        match flag {
            "-h" | "--help" => return Ok(None),
            "--plan" => f.plan = Some(PathBuf::from(next(&mut i)?)),
            "--plan-digest" => f.plan_digest = Some(next(&mut i)?),
            "--log" => f.log = Some(PathBuf::from(next(&mut i)?)),
            "--out" => f.out = Some(PathBuf::from(next(&mut i)?)),
            "--roots-dir" => f.roots_dir = Some(PathBuf::from(next(&mut i)?)),
            "--build-store" => {
                let trimmed = next(&mut i)?.trim().to_owned();
                f.build_store = (!builds::normalize_url(&trimmed).is_empty()).then_some(trimmed);
            }
            "--build-store-key" => {
                let trimmed = next(&mut i)?.trim().to_owned();
                f.build_store_key = (!trimmed.is_empty()).then_some(trimmed);
            }
            "--max-silent-time" => {
                f.max_silent_time = Some(parse_u32_pos(&next(&mut i)?, "--max-silent-time")?);
            }
            "--build-timeout" => {
                f.build_timeout = Some(parse_u32_pos(&next(&mut i)?, "--build-timeout")?);
            }
            "--run-timeout" => {
                f.run_timeout = Some(parse_u32_pos(&next(&mut i)?, "--run-timeout")?);
            }
            other => return Err(err(format!("unknown flag {other:?}"))),
        }
        i += 1;
    }
    Ok(Some(f))
}

fn usage() -> &'static str {
    "usage: burrow-flake-check shared --plan <PATH> --plan-digest <DIGEST> [OPTIONS]

Build `plan.shared_cold` derivations once in the plan job before legs start.

Options:
  --plan <PATH>             Canonical plan JSON emitted by `plan`
  --plan-digest <DIGEST>    Expected SHA-256 digest of --plan (default: PLAN_DIGEST)
  --log <PATH>              Write shared cold build log to PATH
  --out <PATH>              Write shared cold outcome JSON to PATH
  --roots-dir <PATH>        Directory for temporary GC roots
  --build-store <URL>       Read-only build store substituter URL
  --build-store-key <KEY>   Public key for --build-store
  --max-silent-time <SECS>  Per-build silence timeout (default: 3600)
  --build-timeout <SECS>    Per-build hard deadline in seconds (default: BURROW_BUILD_TIMEOUT)
  --run-timeout <SECS>      Whole-build wall-clock deadline (default: 10800)"
}

/// Read a [`SharedBuildOutcome`] JSON file written by `burrow-flake-check shared`.
pub fn read_shared_outcome(path: &Path) -> Result<SharedBuildOutcome> {
    let bytes =
        fs::read(path).map_err(|e| err(format!("couldn't read {}: {e}", path.display())))?;
    let outcome: SharedBuildOutcome = serde_json::from_slice(&bytes)
        .map_err(|e| err(format!("invalid shared outcome {}: {e}", path.display())))?;
    Ok(outcome)
}

/// CLI entrypoint for `burrow-flake-check shared`.
pub fn shared_cli(args: &[String]) -> Result<bool> {
    let Some(f) = parse_shared_flags(args)? else {
        println!("{}", usage());
        return Ok(true);
    };
    let non_empty = |k: &str| {
        env::var(k)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let plan_path = f.plan.ok_or_else(|| err("shared requires --plan <PATH>"))?;
    let plan_digest = f
        .plan_digest
        .or_else(|| non_empty("PLAN_DIGEST"))
        .ok_or_else(|| err("shared requires --plan-digest <DIGEST> (or PLAN_DIGEST)"))?;
    let log_path = f.log.unwrap_or_else(|| {
        let rt = var("RUNNER_TEMP");
        if !rt.is_empty() {
            PathBuf::from(rt).join("shared.log")
        } else {
            env::temp_dir().join("shared.log")
        }
    });
    let build_store = f.build_store.or_else(|| {
        non_empty("BUILDS_SUBSTITUTER")
            .or_else(|| non_empty("BUILDS"))
            .filter(|u| !builds::normalize_url(u).is_empty())
    });
    let build_store_key = f.build_store_key.or_else(|| {
        non_empty("BURROW_BUILDS_PUBLIC_KEY").or_else(|| non_empty("BUILDS_PUBLIC_KEY"))
    });
    let build_timeout = match f.build_timeout {
        Some(v) => Some(v),
        None => match non_empty("BURROW_BUILD_TIMEOUT") {
            Some(raw) => Some(parse_u32_pos(&raw, "BURROW_BUILD_TIMEOUT")?),
            None => None,
        },
    };
    let run_timeout = Duration::from_secs(u64::from(f.run_timeout.unwrap_or(RUN_SECONDS)));
    let outcome = run_shared_cold(&SharedColdOptions {
        plan_path: &plan_path,
        plan_digest: &plan_digest,
        log_path: &log_path,
        roots_dir: f.roots_dir.as_deref(),
        build_store: build_store.as_deref(),
        build_store_key: build_store_key.as_deref(),
        max_silent_time: f.max_silent_time.unwrap_or(SILENT_SECONDS),
        build_timeout,
        run_timeout,
    })?;
    let rendered = serde_json::to_vec_pretty(&outcome)?;
    if let Some(out) = &f.out {
        write_file_creating_parents(out, &rendered)?;
    } else {
        io::stdout().write_all(&rendered)?;
        io::stdout().write_all(b"\n")?;
    }
    Ok(outcome.status == GateVerdict::Pass)
}
