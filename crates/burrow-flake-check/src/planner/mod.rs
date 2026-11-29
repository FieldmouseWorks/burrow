//! Pure flake gate planner (`burrow-flake-check plan`):
//! evaluates a flake's outputs once under `eval-apart` isolation and memory
//! budgeting, queries the local store and configured build store for each
//! check's derivation closure and provenance, extracts shared cold derivations
//! for the plan job, shares out remaining checks across at most `max_legs` legs
//! weighted by cold work, and emits canonical JSON with its SHA-256 digest.
pub(crate) mod graph;
pub(crate) mod nix;

#[cfg(test)]
mod tests;

use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Schema identifier carried by every emitted plan so downstream legs and join
/// can check the contract before trusting derivations or tree identity.
pub const CONTRACT: &str = "burrow-flake-plan/v1";

/// Default leg cap when neither `--max-legs`, `BURROW_MAX_LEGS`, nor `LEGS` is
/// supplied. Callers may raise this arbitrarily (e.g. 32–40+).
pub const DEFAULT_MAX_LEGS: usize = 12;

/// Canonical plan emitted by `burrow-flake-check plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatePlan {
    pub contract: String,
    pub tree: TreeIdentity,
    pub system: String,
    pub eval_apart: bool,
    pub max_legs: usize,
    pub store: StoreInfo,
    pub timing: PlanTiming,
    pub unknown_outputs: Vec<String>,
    pub outputs: Vec<EvaluatedOutput>,
    pub checks: Vec<PlannedCheck>,
    pub shared_cold: Vec<SharedColdDrv>,
    pub legs: Vec<PlannedLeg>,
    pub summary: PlanSummary,
}

/// Tree identity captured from the checkout (or supplied via `--tree`) so legs
/// and join can verify that every build belongs to the same tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeIdentity {
    pub git_tree: Option<String>,
    pub git_commit: Option<String>,
    pub dirty: bool,
    pub flake_subpath: String,
}

/// Store configuration observed during planning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreInfo {
    pub store_dir: String,
    pub build_store: Option<String>,
    pub build_store_public_key: Option<String>,
    pub substituters: Vec<String>,
}

/// Wall-clock timings kept strictly separate from build time and runner queue
/// wait (for #1549, #772, and Stage 4 #996).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanTiming {
    pub discovery_ms: u64,
    pub eval_ms: u64,
    pub eval_outputs_sum_ms: u64,
    pub store_query_ms: u64,
    pub total_ms: u64,
    pub build_ms: Option<u64>,
    pub queue_wait_ms: Option<u64>,
}

/// Every flake output evaluated during the single planning pass, with its own
/// per-output evaluation duration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluatedOutput {
    pub what: String,
    pub check: bool,
    pub name: Option<String>,
    pub nixos: bool,
    pub drv: Option<String>,
    pub eval_ms: u64,
}

/// Classification of a check under `checks.<system>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Cached,
    Build,
    Skipped,
}

/// Where an already-built check (or individual output) was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheSource {
    Local,
    BuildStore,
    Substituter,
    Mixed,
}

/// One check's store status, cold derivations, cost, and leg assignment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedCheck {
    pub name: String,
    pub what: String,
    pub drv: String,
    pub outputs: BTreeMap<String, String>,
    pub eval_ms: u64,
    pub status: CheckStatus,
    pub cache_source: Option<CacheSource>,
    pub output_cache_sources: BTreeMap<String, CacheSource>,
    pub built_by: Option<String>,
    pub cold_drvs: Vec<String>,
    pub shared_cold_drvs: Vec<String>,
    pub leg_cold_drvs: Vec<String>,
    pub cost: u64,
    pub assigned_leg: Option<usize>,
}

/// A cold derivation needed by more than one check that no store holds: built
/// once and uploaded by the plan job before any leg starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedColdDrv {
    pub drv: String,
    pub name: String,
    pub outputs: BTreeMap<String, String>,
    pub needed_by: Vec<String>,
    pub is_root: bool,
}

/// One leg's disjoint share of remaining checks to build, weighted by cold work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedLeg {
    pub leg: usize,
    pub cost: u64,
    pub checks: Vec<String>,
    pub drvs: Vec<String>,
    pub cold_drvs: Vec<String>,
}

/// Roll-up counts for matrix generation and quick inspection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub total_outputs: usize,
    pub total_checks: usize,
    pub cached_checks: usize,
    pub skipped_checks: usize,
    pub checks_to_build: usize,
    pub shared_cold_drvs: usize,
    pub leg_derivations_to_build: usize,
    pub leg_count: usize,
    pub nothing_to_build: bool,
}

/// The emitted plan together with its canonical JSON bytes and SHA-256 digest.
#[derive(Debug, Clone)]
pub struct PlanOutput {
    pub plan: GatePlan,
    pub canonical_json: Vec<u8>,
    pub digest: String,
}

/// Inputs to `burrow-flake-check plan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanOptions {
    pub flake: PathBuf,
    pub system: Option<String>,
    pub max_legs: usize,
    pub skip: BTreeSet<String>,
    pub build_store: Option<String>,
    pub build_store_key: Option<String>,
    pub out: Option<PathBuf>,
    pub digest_out: Option<PathBuf>,
    pub roots_dir: Option<PathBuf>,
    pub tree_override: Option<String>,
}

/// Serialize `plan` into compact, recursively key-sorted canonical JSON bytes
/// so its SHA-256 digest is deterministic across any reader or writer.
pub fn canonical_json(plan: &GatePlan) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Sorted<'a> {
        Value(&'a serde_json::Value),
        Array(Vec<Sorted<'a>>),
        Object(BTreeMap<&'a str, Sorted<'a>>),
    }
    impl<'a> Sorted<'a> {
        fn new(v: &'a serde_json::Value) -> Self {
            match v {
                serde_json::Value::Array(a) => Self::Array(a.iter().map(Self::new).collect()),
                serde_json::Value::Object(m) => {
                    Self::Object(m.iter().map(|(k, v)| (k.as_str(), Self::new(v))).collect())
                }
                other => Self::Value(other),
            }
        }
    }
    let val = serde_json::to_value(plan)?;
    Ok(serde_json::to_vec(&Sorted::new(&val))?)
}

/// Lowercase 64-character hex SHA-256 digest of `bytes`.
pub fn plan_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Verify canonical plan bytes against `expected_digest` (accepting either raw
/// 64-char hex or `sha256:<hex>`) and deserialize the [`GatePlan`].
pub fn verify_plan(bytes: &[u8], expected_digest: &str) -> Result<GatePlan> {
    let expected = expected_digest
        .trim()
        .strip_prefix("sha256:")
        .unwrap_or(expected_digest.trim());
    if expected.len() != 64
        || !expected
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(err(format!(
            "invalid SHA-256 plan digest: {expected_digest:?}"
        )));
    }
    let actual = plan_digest(bytes);
    if actual != expected {
        return Err(err(format!(
            "plan digest mismatch: expected {expected}, got {actual}"
        )));
    }
    let plan: GatePlan = serde_json::from_slice(bytes)?;
    if plan.contract != CONTRACT {
        return Err(err(format!(
            "unexpected plan contract {:?}, expected {CONTRACT:?}",
            plan.contract
        )));
    }
    Ok(plan)
}

/// Parse a positive leg cap (no artificial upper limit such as 12; supports
/// 32, 40+, etc.).
pub(crate) fn parse_max_legs(raw: &str, source: &str) -> Result<usize> {
    let trimmed = raw.trim();
    let n = trimmed
        .parse::<usize>()
        .map_err(|_| err(format!("{source}: {raw:?} is not a positive integer")))?;
    if n == 0 {
        return Err(err(format!("{source} must be at least 1")));
    }
    Ok(n)
}

/// Parse `plan` CLI arguments with environment fallbacks.
pub(crate) fn parse_args<F>(args: &[String], mut env_var: F) -> Result<Option<PlanOptions>>
where
    F: FnMut(&str) -> Option<String>,
{
    let non_empty = |v: Option<String>| v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());

    let mut flake = PathBuf::from(".");
    let mut system: Option<String> = None;
    let mut max_legs_cli: Option<usize> = None;
    let mut skip_cli: Vec<String> = Vec::new();
    let mut skip_seen = false;
    let mut build_store_cli: Option<String> = None;
    let mut build_store_key_cli: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut digest_out: Option<PathBuf> = None;
    let mut roots_dir: Option<PathBuf> = None;
    let mut tree_override: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next = |i: &mut usize, flag: &str| -> Result<String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| err(format!("{flag} requires a value")))
        };
        match arg {
            "-h" | "--help" => return Ok(None),
            "--flake" => flake = PathBuf::from(next(&mut i, "--flake")?),
            "--system" => system = Some(next(&mut i, "--system")?),
            "--max-legs" => {
                let v = next(&mut i, "--max-legs")?;
                max_legs_cli = Some(parse_max_legs(&v, "--max-legs")?);
            }
            "--skip" => {
                skip_seen = true;
                skip_cli.push(next(&mut i, "--skip")?);
            }
            "--build-store" => {
                let v = next(&mut i, "--build-store")?;
                let trimmed = v.trim().to_owned();
                build_store_cli = (!builds::normalize_url(&trimmed).is_empty()).then_some(trimmed);
            }
            "--build-store-key" => {
                let v = next(&mut i, "--build-store-key")?;
                let trimmed = v.trim().to_owned();
                build_store_key_cli = (!trimmed.is_empty()).then_some(trimmed);
            }
            "--out" => out = Some(PathBuf::from(next(&mut i, "--out")?)),
            "--digest-out" => digest_out = Some(PathBuf::from(next(&mut i, "--digest-out")?)),
            "--roots-dir" => roots_dir = Some(PathBuf::from(next(&mut i, "--roots-dir")?)),
            "--tree" => {
                let v = next(&mut i, "--tree")?;
                let trimmed = v.trim().to_owned();
                if trimmed.is_empty() {
                    return Err(err("--tree requires a non-empty value"));
                }
                tree_override = Some(trimmed);
            }
            other if other.starts_with('-') => {
                return Err(err(format!("unknown flag {other:?}")));
            }
            positional => {
                if flake == Path::new(".") {
                    flake = PathBuf::from(positional);
                } else {
                    return Err(err(format!("unexpected argument {positional:?}")));
                }
            }
        }
        i += 1;
    }

    let max_legs = match max_legs_cli {
        Some(n) => n,
        None => {
            if let Some(v) = non_empty(env_var("BURROW_MAX_LEGS")) {
                parse_max_legs(&v, "BURROW_MAX_LEGS")?
            } else if let Some(v) = non_empty(env_var("LEGS")) {
                parse_max_legs(&v, "LEGS")?
            } else {
                DEFAULT_MAX_LEGS
            }
        }
    };

    let mut skip = BTreeSet::new();
    if skip_seen {
        for item in &skip_cli {
            for name in item.split_whitespace() {
                skip.insert(name.to_owned());
            }
        }
    } else if let Some(v) = non_empty(env_var("SKIP")) {
        for name in v.split_whitespace() {
            skip.insert(name.to_owned());
        }
    }

    let build_store = build_store_cli.or_else(|| {
        non_empty(env_var("BUILDS_SUBSTITUTER"))
            .or_else(|| non_empty(env_var("BUILDS")))
            .filter(|u| !builds::normalize_url(u).is_empty())
    });

    let build_store_key = build_store_key_cli.or_else(|| {
        non_empty(env_var("BURROW_BUILDS_PUBLIC_KEY"))
            .or_else(|| non_empty(env_var("BUILDS_PUBLIC_KEY")))
    });

    Ok(Some(PlanOptions {
        flake,
        system,
        max_legs,
        skip,
        build_store,
        build_store_key,
        out,
        digest_out,
        roots_dir,
        tree_override,
    }))
}

fn usage() -> &'static str {
    "usage: burrow-flake-check plan [OPTIONS] [FLAKE]

Options:
  --flake <PATH>            Flake directory (default: .)
  --system <SYSTEM>         Target Nix system (default: nix config show system)
  --max-legs <N>            Maximum legs to emit (default: BURROW_MAX_LEGS, LEGS, or 12)
  --skip <NAMES>            Space-separated check names to skip (default: SKIP)
  --build-store <URL>       Build store URL (default: BUILDS_SUBSTITUTER or BUILDS)
  --build-store-key <KEY>   Build store public key (default: BURROW_BUILDS_PUBLIC_KEY)
  --out <PATH>              Write canonical JSON plan to PATH (default: stdout)
  --digest-out <PATH>       Write SHA-256 plan digest to PATH
  --roots-dir <PATH>        Keep GC roots for evaluated derivations in PATH
  --tree <OID>              Explicit tree identity override"
}

/// Execute `burrow-flake-check plan`, returning the canonical plan and digest.
pub fn run_plan(opts: &PlanOptions) -> Result<PlanOutput> {
    let plan = nix::plan_flake(opts)?;
    let canonical_json = canonical_json(&plan)?;
    let digest = plan_digest(&canonical_json);
    let verified = verify_plan(&canonical_json, &digest)?;
    Ok(PlanOutput {
        plan: verified,
        canonical_json,
        digest,
    })
}

/// CLI entrypoint for `burrow-flake-check plan`.
pub fn cli(args: &[String]) -> Result<()> {
    let Some(opts) = parse_args(args, |k| env::var(k).ok())? else {
        println!("{}", usage());
        return Ok(());
    };
    let output = run_plan(&opts)?;
    if let Some(digest_path) = &opts.digest_out {
        if let Some(parent) = digest_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        save(digest_path, format!("{}\n", output.digest))?;
    }
    if let Some(out_path) = &opts.out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        save(out_path, &output.canonical_json)?;
        let s = &output.plan.summary;
        println!(
            "plan_digest=sha256:{} legs={} shared_cold={} checks_to_build={} cached_checks={} nothing_to_build={}",
            output.digest,
            s.leg_count,
            s.shared_cold_drvs,
            s.checks_to_build,
            s.cached_checks,
            s.nothing_to_build,
        );
    } else {
        io::stdout().write_all(&output.canonical_json)?;
        io::stdout().flush()?;
        if opts.digest_out.is_none() {
            eprintln!("plan_digest=sha256:{}", output.digest);
        }
    }
    Ok(())
}
