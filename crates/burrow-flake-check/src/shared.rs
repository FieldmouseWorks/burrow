//! CLI entrypoint for building `plan.shared_cold` derivations in the `plan`
//! job (`burrow-flake-check shared`) before any leg starts, and loading its
//! outcome JSON in `burrow-flake-check join`.
use super::*;
use crate::builds::flags::CommonBuildFlags;
use crate::leg::{SharedBuildOutcome, SharedColdOptions, run_shared_cold};
use crate::result::{GateVerdict, write_file_creating_parents};
use std::time::Duration;

#[derive(Default)]
struct SharedCliFlags {
    plan: Option<PathBuf>,
    plan_digest: Option<String>,
    log: Option<PathBuf>,
    out: Option<PathBuf>,
    roots_dir: Option<PathBuf>,
    build: CommonBuildFlags,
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
        if f.build.take(flag, || next(&mut i))? {
            i += 1;
            continue;
        }
        match flag {
            "-h" | "--help" => return Ok(None),
            "--plan" => f.plan = Some(PathBuf::from(next(&mut i)?)),
            "--plan-digest" => f.plan_digest = Some(next(&mut i)?),
            "--log" => f.log = Some(PathBuf::from(next(&mut i)?)),
            "--out" => f.out = Some(PathBuf::from(next(&mut i)?)),
            "--roots-dir" => f.roots_dir = Some(PathBuf::from(next(&mut i)?)),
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
    let mut env_var = |k: &str| env::var(k).ok();
    let build = f.build.store_from_env(&mut env_var);
    let build_timeout = build.build_seconds(&mut env_var)?;
    let run_timeout = Duration::from_secs(u64::from(build.run_seconds()));
    let outcome = run_shared_cold(&SharedColdOptions {
        plan_path: &plan_path,
        plan_digest: &plan_digest,
        log_path: &log_path,
        roots_dir: f.roots_dir.as_deref(),
        build_store: build.build_store.as_deref(),
        build_store_key: build.build_store_key.as_deref(),
        max_silent_time: build.silent_seconds(),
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
