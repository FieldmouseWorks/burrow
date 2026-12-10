//! Nix evaluation and store probing for `burrow-flake-check plan`.
//! Evaluates a flake's outputs once, in batches under memory budgeting
//! (`batch.rs`), then queries the local store, configured build store (including
//! provenance metadata when present), and active substituters.
use super::graph::{PlanInputs, StoreFacts, compute_plan, parse_derivations, parse_dry_run};
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Temp directory for planning: prefers `RUNNER_TEMP` when set and non-empty,
/// falling back to `std::env::temp_dir()` so `plan` runs cleanly with no
/// GitHub Actions environment.
fn plan_temp_base() -> PathBuf {
    env::var("RUNNER_TEMP")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn git_in(dir: &Path, args: &[&str]) -> Command {
    let mut c = cmd("git", &["-C", s(dir)]);
    c.args(args);
    c
}

/// Inspect the flake checkout's git identity and snapshot it so Nix evaluates
/// a frozen copy just as `eval-apart` does.
fn snapshot_and_identify(
    flake_dir: &Path,
    source: &Path,
    tree_override: Option<&str>,
) -> Result<(PathBuf, TreeIdentity)> {
    let flake_abs = fs::canonicalize(flake_dir)
        .map_err(|e| err(format!("flake path {}: {e}", flake_dir.display())))?;
    let top = output(git_in(&flake_abs, &["rev-parse", "--show-toplevel"]))?;
    if top.status.success() {
        let top_dir = text_output(top.stdout)?;
        let top_path = Path::new(&top_dir);
        let prefix = string(git_in(&flake_abs, &["rev-parse", "--show-prefix"]))?;
        let changed = string(git_in(
            top_path,
            &[
                "status",
                "--porcelain",
                "--untracked-files=no",
                "--ignore-submodules=untracked",
            ],
        ))?;
        let dirty = !changed.is_empty();
        let git_commit = output(git_in(
            top_path,
            &["rev-parse", "-q", "--verify", "HEAD^{commit}"],
        ))?
        .status
        .success()
        .then(|| {
            string(git_in(
                top_path,
                &["rev-parse", "--verify", "HEAD^{commit}"],
            ))
            .ok()
        })
        .flatten();
        let git_tree = if let Some(explicit) = tree_override {
            Some(explicit.to_owned())
        } else if !dirty {
            output(git_in(
                top_path,
                &["rev-parse", "-q", "--verify", "HEAD^{tree}"],
            ))?
            .status
            .success()
            .then(|| string(git_in(top_path, &["rev-parse", "--verify", "HEAD^{tree}"])).ok())
            .flatten()
        } else {
            None
        };
        snapshot::snapshot(top_path, source)?;
        let identity = TreeIdentity {
            git_tree,
            git_commit,
            dirty,
            flake_subpath: prefix.trim_end_matches('/').to_owned(),
        };
        Ok((source.join(prefix), identity))
    } else {
        checked(cmd("cp", &["-a", s(&flake_abs), s(source)]))?;
        let identity = TreeIdentity {
            git_tree: tree_override.map(str::to_owned),
            git_commit: None,
            dirty: false,
            flake_subpath: String::new(),
        };
        Ok((source.to_path_buf(), identity))
    }
}

/// Read the active Nix store directory (`store-dir` or `NIX_STORE_DIR`).
fn nix_store_dir(cfg: &str) -> String {
    if let Ok(v) = env::var("NIX_STORE_DIR")
        && !v.is_empty()
    {
        return v;
    }
    let mut c = cmd("nix", &["config", "show", "store"]);
    if !cfg.is_empty() {
        c.env("NIX_CONFIG", cfg);
    }
    if let Ok(o) = output(c)
        && o.status.success()
    {
        let raw = String::from_utf8_lossy(&o.stdout);
        if let Some(q) = raw.split('?').nth(1) {
            for pair in q.split('&') {
                if let Some(dir) = pair.strip_prefix("store=") {
                    let dir = dir.trim();
                    if !dir.is_empty() {
                        return dir.to_owned();
                    }
                }
            }
        }
    }
    "/nix/store".to_owned()
}

/// Parse `nix path-info --json --json-format 2` output into the set of present
/// full store paths.
pub(crate) fn parse_path_info_present(
    json: &[u8],
    fallback_store_dir: &str,
) -> Result<BTreeSet<String>> {
    let root: serde_json::Value = serde_json::from_slice(json)?;
    let store_dir = root
        .get("storeDir")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(fallback_store_dir)
        .trim_end_matches('/');
    let mut present = BTreeSet::new();
    if let Some(info) = root.get("info").and_then(serde_json::Value::as_object) {
        for (k, v) in info {
            if !v.is_null() {
                let full = if k.starts_with('/') {
                    k.clone()
                } else {
                    format!("{store_dir}/{k}")
                };
                present.insert(full);
            }
        }
    } else if let Some(obj) = root.as_object() {
        // Older `--json-format 1` fallback: map of full path -> object | null.
        for (k, v) in obj {
            if !v.is_null() && k.starts_with('/') {
                present.insert(k.clone());
            }
        }
    }
    Ok(present)
}

/// Whether `nix path-info` stderr indicates one or more requested paths are
/// absent from the queried store (as Nix 2.36+ reports with a non-zero exit),
/// rather than a store/daemon/network infrastructure failure.
pub(crate) fn is_missing_path_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    (lower.contains("is not valid")
        || lower.contains("does not exist")
        || lower.contains("don't know how to build"))
        && !lower.contains("unable to download")
        && !lower.contains("cannot connect")
        && !lower.contains("connection refused")
        && !lower.contains("timed out")
        && !lower.contains("http error")
}

/// Filter output paths before querying the local store: anything Nix's dry run
/// already marked to fetch is absent locally, and outputs of single-output
/// cold derivations are absent locally (multi-output cold derivations may
/// still have one output present locally while another is cold).
pub(crate) fn local_query_candidates(
    graph: &BTreeMap<String, super::graph::DrvNode>,
    dry: &super::graph::DryRunPlan,
) -> Vec<String> {
    let mut single_output_cold: BTreeSet<&str> = BTreeSet::new();
    for drv in &dry.to_build {
        if let Some(node) = graph.get(drv)
            && node.outputs.len() == 1
            && let Some(out_path) = node.outputs.values().next()
        {
            single_output_cold.insert(out_path.as_str());
        }
    }
    graph
        .values()
        .flat_map(|n| n.outputs.values())
        .filter(|p| !dry.to_fetch.contains(p.as_str()) && !single_output_cold.contains(p.as_str()))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Absence-tolerant batch `nix path-info` query. On Nix versions where
/// `path-info` exits non-zero if any requested path is absent (such as Nix
/// 2.36+), uses any valid partial JSON emitted on stdout or bisects the batch
/// down to individual paths so absent paths are skipped instead of aborting
/// planning, while genuine store/daemon failures still error.
pub(crate) fn query_path_info_with<F>(
    paths: &[String],
    store_dir: &str,
    run_batch: &mut F,
) -> Result<BTreeSet<String>>
where
    F: FnMut(&[String]) -> Result<(bool, Vec<u8>, String)>,
{
    let mut present = BTreeSet::new();
    if paths.is_empty() {
        return Ok(present);
    }
    for chunk in paths.chunks(256) {
        query_chunk(chunk, store_dir, run_batch, &mut present)?;
    }
    Ok(present)
}

fn query_chunk<F>(
    chunk: &[String],
    store_dir: &str,
    run_batch: &mut F,
    present: &mut BTreeSet<String>,
) -> Result<()>
where
    F: FnMut(&[String]) -> Result<(bool, Vec<u8>, String)>,
{
    if chunk.is_empty() {
        return Ok(());
    }
    let (ok, stdout, stderr) = run_batch(chunk)?;
    if ok {
        present.extend(parse_path_info_present(&stdout, store_dir)?);
        return Ok(());
    }
    if is_missing_path_error(&stderr) {
        if !stdout.is_empty()
            && let Ok(found) = parse_path_info_present(&stdout, store_dir)
        {
            present.extend(found);
            return Ok(());
        }
        if chunk.len() == 1 {
            return Ok(());
        }
        let mid = chunk.len() / 2;
        query_chunk(&chunk[..mid], store_dir, run_batch, present)?;
        query_chunk(&chunk[mid..], store_dir, run_batch, present)?;
        return Ok(());
    }
    Err(err(format!("nix path-info failed: {}", stderr.trim())))
}

/// Query which paths in `paths` exist in the local store or in `--store url`.
fn query_path_info(
    store_url: Option<&str>,
    paths: &[String],
    nix_cfg: &str,
    store_dir: &str,
) -> Result<BTreeSet<String>> {
    query_path_info_with(paths, store_dir, &mut |chunk| {
        let mut c = cmd("nix", &["path-info", "--json", "--json-format", "2"]);
        if let Some(url) = store_url {
            c.args(["--store", url]);
        }
        c.args(chunk);
        if !nix_cfg.is_empty() {
            c.env("NIX_CONFIG", nix_cfg);
        }
        c.stdin(Stdio::null());
        let o = output(c)?;
        Ok((
            o.status.success(),
            o.stdout,
            String::from_utf8_lossy(&o.stderr).into_owned(),
        ))
    })
}

/// Extract the 32-character Nix store hash prefix from a full store path.
pub(crate) fn store_path_hash(path: &str) -> Option<&str> {
    let base = path.rsplit('/').next()?;
    let (hash, rest) = base.split_once('-')?;
    if hash.len() == 32 && !rest.is_empty() {
        Some(hash)
    } else {
        None
    }
}

/// Parse store provenance JSON (`{"run": "..."}` or `{"built_by": "..."}` or
/// `{"builtBy": "..."}`).
pub(crate) fn parse_provenance_json(bytes: &[u8]) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    for key in ["run", "built_by", "builtBy"] {
        if let Some(s) = val.get(key).and_then(serde_json::Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Parse optional provenance header from a `.narinfo` file (`BuiltBy: ...` or
/// `Burrow-Run: ...`).
pub(crate) fn parse_narinfo_provenance(text: &str) -> Option<String> {
    for line in text.lines() {
        for prefix in ["BuiltBy:", "Burrow-Run:"] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let trimmed = rest.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

/// The most a build store's metadata file is read of.
const METADATA_BYTES: u64 = 1 << 20;

/// How long one metadata file may take to come, as curl's `--max-time` gave
/// it before.
const METADATA_SECONDS: u64 = 5;

/// Which run built a path, from the build store's metadata files: read from
/// its directory for a `file://` store, or asked over HTTP(S) through one
/// agent, whose connections every file asked for shares (rather than a curl
/// and a connection of its own for each).
pub(crate) struct Provenance {
    base: String,
    agent: ureq::Agent,
}

impl Provenance {
    pub(crate) fn new(build_store: &str) -> Self {
        let config = ureq::Agent::config_builder()
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .timeout_global(Some(std::time::Duration::from_secs(METADATA_SECONDS)))
            // An answer elsewhere isn't the store's.
            .max_redirects(0)
            // Every status is read here: only a success has the file.
            .http_status_as_error(false)
            .build();
        Self {
            base: builds::normalize_url(build_store).to_owned(),
            agent: ureq::Agent::new_with_config(config),
        }
    }

    /// A small metadata file, or `None` if it's absent or out of reach.
    fn fetch(&self, filename: &str) -> Option<Vec<u8>> {
        if let Some(dir) = self.base.strip_prefix("file://") {
            return fs::read(Path::new(dir).join(filename)).ok();
        }
        if !self.base.starts_with("http://") && !self.base.starts_with("https://") {
            return None;
        }
        let mut r = self
            .agent
            .get(&format!("{}/{filename}", self.base))
            .call()
            .ok()?;
        // Read whole, so its connection goes back for the next file.
        let body = r
            .body_mut()
            .with_config()
            .limit(METADATA_BYTES)
            .read_to_vec()
            .ok()?;
        r.status().is_success().then_some(body)
    }

    /// Which run built `store_path`: `<hash>.provenance.json`'s, or else
    /// `BuiltBy:` / `Burrow-Run:` in `<hash>.narinfo`.
    pub(crate) fn query(&self, store_path: &str) -> Option<String> {
        let hash = store_path_hash(store_path)?;
        if let Some(bytes) = self.fetch(&format!("{hash}.provenance.json"))
            && let Some(run) = parse_provenance_json(&bytes)
        {
            return Some(run);
        }
        let bytes = self.fetch(&format!("{hash}.narinfo"))?;
        parse_narinfo_provenance(std::str::from_utf8(&bytes).ok()?)
    }
}

/// Which of `paths` the store doesn't hold, from one `nix-store`.
fn invalid_paths(paths: &[&str]) -> Result<BTreeSet<String>> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut c = cmd("nix-store", &["--check-validity", "--print-invalid"]);
    c.args(paths);
    Ok(lines(&text_output(checked(c)?)?).into_iter().collect())
}

/// The entries `range` names, evaluated in one nix: each one's output, or
/// why it failed, once the evaluation as a whole did; an error if it
/// didn't (for [`batch::bisect`] to split). Each derivation is rooted as
/// it was given, then the batch's derivations are checked in the store
/// together.
fn evaluate_batch(
    (flake, system, entries, roots): (&Path, &str, &[gate::PlanEntry], &Path),
    range: std::ops::Range<usize>,
    slot: &memory::Slot,
) -> Result<Vec<Result<EvaluatedOutput>>> {
    let at: Vec<usize> = range.collect();
    let what = match at[..] {
        [i] => entries[i].what.clone(),
        _ => format!(
            "{} outputs, {} to {}",
            at.len(),
            entries[at[0]].what,
            entries[at[at.len() - 1]].what
        ),
    };
    let started = Instant::now();
    let mut c = gate::evaluate(flake, system, Some(&at));
    batch::capped(&mut c, at.len());
    let o = slot.output(c, &format!("evaluating {what}"))?;
    let ms = elapsed_ms(started);
    let shares = batch::shares(ms, at.len());
    // Said as each finishes, so a long plan shows how far it's got.
    let took = format!("{:.1}s", Duration::from_millis(ms).as_secs_f64());
    if !verdict::passed("nix eval", o.status)? {
        let stderr = String::from_utf8_lossy(&o.stderr);
        if at.len() > 1 && batch::out_of_heap(&stderr) {
            eprintln!("{what} ran out of their heap in {took}: evaluating them apart");
            return Err(Box::new(batch::OutOfHeap(format!(
                "{what} ran out of their heap"
            ))));
        }
        if at.len() > 1 {
            let why = stderr.trim().lines().last().unwrap_or("no reason given");
            eprintln!("{what} didn't evaluate together in {took} ({why}): splitting them");
        }
        return Err(failed(format!(
            "evaluation of {what} failed: {}",
            stderr.trim()
        )));
    }
    eprintln!("evaluated {what} in {took}");
    let got: Vec<gate::EvalOut> = serde_json::from_slice(&o.stdout)?;
    if got.len() != at.len() {
        return Err(err(format!("evaluating {what} gave {} answers", got.len())));
    }
    let drvs: Vec<Option<String>> = at
        .iter()
        .zip(got)
        .map(|(&i, g)| (!entries[i].nixos).then(|| g.drv.unwrap_or_default()))
        .collect();
    let rooted: Vec<Option<Result<()>>> = at
        .iter()
        .zip(&drvs)
        .map(|(i, drv)| match drv.as_deref() {
            Some(d) if !d.is_empty() => Some(root(d, &roots.join(i.to_string()))),
            _ => None,
        })
        .collect();
    let given: Vec<&str> = drvs
        .iter()
        .flatten()
        .filter(|d| !d.is_empty())
        .map(String::as_str)
        .collect();
    let invalid = invalid_paths(&given);
    let mut each = Vec::with_capacity(at.len());
    for (k, ((&i, drv), rooted)) in at.iter().zip(drvs).zip(rooted).enumerate() {
        let entry = &entries[i];
        let output = |drv| EvaluatedOutput {
            what: entry.what.clone(),
            check: entry.check,
            name: entry.name.clone(),
            nixos: entry.nixos,
            drv,
            eval_ms: shares[k],
        };
        let none = || failed(format!("evaluating {} gave no derivation", entry.what));
        each.push(match (drv, rooted) {
            (None, _) => Ok(output(None)),
            (Some(_), None) => Err(none()),
            (Some(drv), Some(rooted)) => match &invalid {
                Err(e) => Err(err(format!(
                    "can't tell whether {drv} is in the store: {e}"
                ))),
                Ok(invalid) if invalid.contains(&drv) => Err(if rooted.is_err() {
                    none()
                } else {
                    failed(format!("path '{drv}' is not valid"))
                }),
                Ok(_) => rooted.map(|()| output(Some(drv))),
            },
        });
    }
    Ok(each)
}

/// Every entry's output, from evaluations of up to [`batch::size`] entries
/// each, side by side as memory lets them be; a batch that fails is split
/// until what fails is alone ([`batch::bisect`]). The first entry, in plan
/// order, that didn't evaluate fails it all.
fn evaluate_outputs(
    flake: &Path,
    system: &str,
    entries: &[gate::PlanEntry],
    roots: &Path,
) -> Result<Vec<EvaluatedOutput>> {
    let size = batch::size()?;
    let batches = batch::chunks(0..entries.len(), size);
    let side = memory::side();
    eprintln!(
        "{} outputs to evaluate, {} side by side",
        entries.len(),
        side.get()
    );
    eprintln!(
        "{} evaluations, of {size} outputs at most each",
        batches.len()
    );
    let results = batch::bisect(entries.len(), batches, |round| {
        memory::parallel_batches(round, &side, |range, slot| {
            evaluate_batch((flake, system, entries, roots), range.clone(), slot)
        })
    })?;
    let mut evaluated = Vec::with_capacity(results.len());
    for (entry, res) in entries.iter().zip(results) {
        eprintln!("evaluating {}", entry.what);
        evaluated.push(res??);
    }
    Ok(evaluated)
}

fn probe_stores(
    unique_check_drvs: &[String],
    build_store: Option<&str>,
    nix_cfg: &str,
    store_dir: &str,
) -> Result<(BTreeMap<String, super::graph::DrvNode>, StoreFacts)> {
    if unique_check_drvs.is_empty() {
        return Ok((BTreeMap::new(), StoreFacts::default()));
    }
    let mut show_cmd = cmd("nix", &["derivation", "show", "-r"]);
    show_cmd.args(unique_check_drvs.iter().map(|d| format!("{d}^*")));
    if !nix_cfg.is_empty() {
        show_cmd.env("NIX_CONFIG", nix_cfg);
    }
    let drv_json = checked(show_cmd)?;
    let graph = parse_derivations(&drv_json, store_dir)?;

    // Run dry-run first against local store + configured build store +
    // upstream substituters (respecting signature verification) so absent
    // outputs are skipped before querying local path-info.
    let mut dry_cmd = cmd("nix", &["build", "--dry-run", "--no-link"]);
    dry_cmd.args(unique_check_drvs.iter().map(|d| format!("{d}^*")));
    if !nix_cfg.is_empty() {
        dry_cmd.env("NIX_CONFIG", nix_cfg);
    }
    dry_cmd.stdin(Stdio::null());
    let dry_out = output(dry_cmd)?;
    if !dry_out.status.success() {
        return Err(err(format!(
            "nix build --dry-run failed ({}): {}",
            dry_out.status,
            String::from_utf8_lossy(&dry_out.stderr).trim()
        )));
    }
    let dry = parse_dry_run(&String::from_utf8_lossy(&dry_out.stderr));

    let local_candidates = local_query_candidates(&graph, &dry);
    let local_paths = query_path_info(None, &local_candidates, nix_cfg, store_dir)?;

    let mut build_store_paths = BTreeSet::new();
    let mut build_store_provenance = BTreeMap::new();
    if let Some(url) = build_store {
        let cached_check_output_paths: Vec<String> = unique_check_drvs
            .iter()
            .filter(|d| !dry.to_build.contains(d.as_str()))
            .filter_map(|d| graph.get(d))
            .flat_map(|n| n.outputs.values().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        match query_path_info(Some(url), &cached_check_output_paths, nix_cfg, store_dir) {
            Ok(found) => build_store_paths = found,
            Err(e) => eprintln!("warning: build store {url} query failed (continuing cold): {e}"),
        }
        let provenance = Provenance::new(url);
        for drv in unique_check_drvs {
            if dry.to_build.contains(drv) {
                continue;
            }
            if let Some(node) = graph.get(drv) {
                for out_path in node.outputs.values() {
                    if build_store_paths.contains(out_path)
                        && !build_store_provenance.contains_key(out_path)
                        && let Some(run) = provenance.query(out_path)
                    {
                        build_store_provenance.insert(out_path.clone(), run);
                    }
                }
            }
        }
    }

    Ok((
        graph,
        StoreFacts {
            local_paths,
            build_store_paths,
            build_store_provenance,
            cold_drvs: dry.to_build,
            fetched_paths: dry.to_fetch,
        },
    ))
}

fn reject_nix_config(flake: &Path) -> Result<()> {
    if text_output(judged(cmd(
        "nix-instantiate",
        &[
            "--eval",
            "--argstr",
            "f",
            s(&flake.join("flake.nix")),
            "--expr",
            "{ f }: (import f) ? nixConfig",
        ],
    ))?)?
        == "true"
    {
        return Err(failed(
            "eval-apart can't carry this flake's nixConfig to every evaluation and build",
        ));
    }
    Ok(())
}

fn collect_check_drvs(evaluated: &[EvaluatedOutput], skip: &BTreeSet<String>) -> Vec<String> {
    let mut unique = BTreeSet::new();
    for o in evaluated {
        if o.check {
            if o.name.as_deref().is_some_and(|n| skip.contains(n)) {
                eprintln!("not building {}", o.what);
            } else if let Some(drv) = &o.drv {
                unique.insert(drv.clone());
            }
        }
    }
    unique.into_iter().collect()
}

/// Evaluate the flake once under `eval-apart`, query local and build stores,
/// and return the computed [`GatePlan`].
pub fn plan_flake(opts: &PlanOptions) -> Result<GatePlan> {
    // Keep memory-budget diagnostics off stdout so canonical JSON stdout stays
    // valid even inside sandboxes where cgroup limits are unreadable.
    memory::log_to_stderr(true);
    let mut disk = crate::result::DiskSpace::start(
        env::var_os("NIX_STORE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .as_deref()
            .or(Some(Path::new("/nix/store"))),
    );
    let total_started = Instant::now();
    let system = match &opts.system {
        Some(s) => s.clone(),
        None => system()?,
    };
    let work = Work::new_in(&plan_temp_base(), "flake-plan")?;
    let source = work.0.join("source");
    let (flake, tree) = snapshot_and_identify(&opts.flake, &source, opts.tree_override.as_deref())?;
    reject_nix_config(&flake)?;

    let eval_started = Instant::now();
    let discovery_started = Instant::now();
    let plan_bytes = judged(gate::evaluate(&flake, &system, None))?;
    let discovery_ms = elapsed_ms(discovery_started);
    let raw_plan: gate::Plan = serde_json::from_slice(&plan_bytes)?;
    if !raw_plan.other.is_empty() {
        return Err(failed(format!(
            "eval-apart doesn't check apps, overlays, hydraJobs, bundlers or the old default* outputs, and this flake has {}",
            serde_json::to_string(&raw_plan.other)?
        )));
    }
    for unknown in &raw_plan.unknown {
        eprintln!("warning: unknown flake output '{unknown}'");
    }

    let roots = match &opts.roots_dir {
        Some(dir) => {
            fs::create_dir_all(dir)?;
            dir.clone()
        }
        None => {
            let r = work.0.join("roots");
            fs::create_dir(&r)?;
            r
        }
    };

    let evaluated = evaluate_outputs(&flake, &system, &raw_plan.entries, &roots)?;
    let eval_ms = elapsed_ms(eval_started);
    let eval_outputs_sum_ms: u64 = evaluated.iter().map(|o| o.eval_ms).sum();

    let store_started = Instant::now();
    let nix_cfg = builds::nix_config_with_read_store(
        &builds::nix_config(),
        opts.build_store.as_deref(),
        opts.build_store_key.as_deref(),
    );
    let unique_check_drvs = collect_check_drvs(&evaluated, &opts.skip);
    let store_dir = unique_check_drvs
        .first()
        .and_then(|d| Path::new(d).parent().map(|p| s(p).to_owned()))
        .unwrap_or_else(|| nix_store_dir(&nix_cfg));
    let substituters = builds::configured_substituters(&nix_cfg).unwrap_or_default();

    let (graph, store_facts) = probe_stores(
        &unique_check_drvs,
        opts.build_store.as_deref(),
        &nix_cfg,
        &store_dir,
    )?;
    let store_query_ms = elapsed_ms(store_started);

    let timing = PlanTiming {
        discovery_ms,
        eval_ms,
        eval_outputs_sum_ms,
        store_query_ms,
        total_ms: elapsed_ms(total_started),
        build_ms: None,
        queue_wait_ms: opts.queue_wait_ms,
    };

    let mut plan = compute_plan(PlanInputs {
        tree,
        system,
        eval_apart: true,
        max_legs: opts.max_legs,
        share_cold: opts.share_cold,
        store: StoreInfo {
            store_dir,
            build_store: opts.build_store.clone(),
            build_store_public_key: opts.build_store_key.clone(),
            substituters,
        },
        timing,
        unknown_outputs: raw_plan.unknown,
        outputs: evaluated,
        skipped: opts.skip.clone(),
        graph,
        store_facts,
    })?;
    disk.finish();
    plan.disk = Some(disk);
    Ok(plan)
}
