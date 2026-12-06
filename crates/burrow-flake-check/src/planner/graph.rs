//! Pure derivation-graph classification, shared cold dependency extraction,
//! and cost-weighted leg share-out. Contains no Nix or filesystem I/O so every
//! planning invariant can be tested deterministically in memory.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// One derivation node extracted from `nix derivation show -r`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrvNode {
    pub path: String,
    pub name: String,
    pub outputs: BTreeMap<String, String>,
    pub input_drvs: BTreeMap<String, Vec<String>>,
}

/// Parsed output of `nix build --dry-run` / `nix-store --realise --dry-run`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DryRunPlan {
    pub to_build: BTreeSet<String>,
    pub to_fetch: BTreeSet<String>,
}

/// Store facts gathered from the local store, configured build store, and Nix's
/// dry-run substitution plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreFacts {
    pub local_paths: BTreeSet<String>,
    pub build_store_paths: BTreeSet<String>,
    /// Store output path -> run identifier from store provenance metadata.
    pub build_store_provenance: BTreeMap<String, String>,
    /// Exact set of derivations that no store holds and Nix will build.
    pub cold_drvs: BTreeSet<String>,
    /// Store paths Nix will substitute from a binary cache.
    pub fetched_paths: BTreeSet<String>,
}

/// All pure inputs required to compute a [`GatePlan`].
#[derive(Debug, Clone)]
pub struct PlanInputs {
    pub tree: TreeIdentity,
    pub system: String,
    pub eval_apart: bool,
    pub max_legs: usize,
    pub share_cold: bool,
    pub store: StoreInfo,
    pub timing: PlanTiming,
    pub unknown_outputs: Vec<String>,
    pub outputs: Vec<EvaluatedOutput>,
    pub skipped: BTreeSet<String>,
    pub graph: BTreeMap<String, DrvNode>,
    pub store_facts: StoreFacts,
}

fn qualify_store_path(store_dir: &str, raw: &str) -> String {
    if raw.starts_with('/') {
        raw.to_owned()
    } else {
        let base = store_dir.trim_end_matches('/');
        format!("{base}/{raw}")
    }
}

/// Parse `nix derivation show -r` JSON in both the Nix 2.34+ v4 envelope
/// (`{ "derivations": { "<basename>.drv": { "inputs": { "drvs": ... }, "outputs": { "out": { "path": "<basename>" } } } } }`)
/// and the older flat format (`{ "/nix/store/<drv>": { "inputDrvs": ..., "outputs": ... } }`).
pub fn parse_derivations(json: &[u8], store_dir: &str) -> Result<BTreeMap<String, DrvNode>> {
    let map = derivations_map(json)?;
    let mut graph = BTreeMap::new();
    for (raw_key, val) in &map {
        let path = qualify_store_path(store_dir, raw_key);
        let name = val
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| builds::name(&path));

        let mut outputs = BTreeMap::new();
        if let Some(obj) = val.get("outputs").and_then(serde_json::Value::as_object) {
            for (out_name, out_val) in obj {
                if let Some(out_path) = out_val
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .filter(|p| !p.is_empty())
                {
                    outputs.insert(out_name.clone(), qualify_store_path(store_dir, out_path));
                }
            }
        }

        let mut input_drvs = BTreeMap::new();
        let raw_inputs = val
            .get("inputs")
            .and_then(|i| i.get("drvs"))
            .or_else(|| val.get("inputDrvs"))
            .and_then(serde_json::Value::as_object);
        if let Some(drvs) = raw_inputs {
            for (dep_key, dep_val) in drvs {
                let dep_path = qualify_store_path(store_dir, dep_key);
                let mut req_outs = Vec::new();
                if let Some(arr) = dep_val.as_array() {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            req_outs.push(s.to_owned());
                        }
                    }
                } else if let Some(arr) =
                    dep_val.get("outputs").and_then(serde_json::Value::as_array)
                {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            req_outs.push(s.to_owned());
                        }
                    }
                }
                req_outs.sort();
                req_outs.dedup();
                input_drvs.insert(dep_path, req_outs);
            }
        }

        graph.insert(
            path.clone(),
            DrvNode {
                path,
                name,
                outputs,
                input_drvs,
            },
        );
    }
    Ok(graph)
}

/// Parse `nix build --dry-run` / `nix-store --realise --dry-run` stderr into
/// exact derivations to build and store paths to fetch.
pub fn parse_dry_run(stderr: &str) -> DryRunPlan {
    enum Section {
        None,
        Build,
        Fetch,
    }
    let mut section = Section::None;
    let mut plan = DryRunPlan::default();
    for line in stderr.lines() {
        let l = line.trim();
        if l.contains("will be built:") {
            section = Section::Build;
        } else if l.contains("will be fetched") {
            section = Section::Fetch;
        } else if l.contains("don't know how to build")
            || l.starts_with("warning:")
            || l.starts_with("error:")
        {
            section = Section::None;
        } else if l.starts_with('/') {
            match section {
                Section::Build if l.ends_with(".drv") => {
                    plan.to_build.insert(l.to_owned());
                }
                Section::Fetch => {
                    plan.to_fetch.insert(l.to_owned());
                }
                _ => {}
            }
        }
    }
    plan
}

/// Pure helper that derives the exact cold derivation set from a derivation
/// graph and the set of output store paths already available in any store.
#[cfg(test)]
pub fn compute_cold_drvs(
    graph: &BTreeMap<String, DrvNode>,
    check_drvs: &[String],
    available_paths: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut cold = BTreeSet::new();
    let mut visited: BTreeSet<(String, Vec<String>)> = BTreeSet::new();
    let mut stack: Vec<(String, Vec<String>)> = Vec::new();
    for drv in check_drvs {
        let req: Vec<String> = graph
            .get(drv)
            .map(|n| n.outputs.keys().cloned().collect())
            .unwrap_or_default();
        stack.push((drv.clone(), req));
    }
    while let Some((drv, req_outs)) = stack.pop() {
        if !visited.insert((drv.clone(), req_outs.clone())) {
            continue;
        }
        let Some(node) = graph.get(&drv) else {
            cold.insert(drv);
            continue;
        };
        let all_present = !node.outputs.is_empty()
            && if req_outs.is_empty() {
                node.outputs.values().all(|p| available_paths.contains(p))
            } else {
                req_outs.iter().all(|out_name| {
                    node.outputs
                        .get(out_name)
                        .is_some_and(|p| available_paths.contains(p))
                })
            };
        if all_present {
            continue;
        }
        cold.insert(drv);
        for (dep_drv, dep_outs) in &node.input_drvs {
            stack.push((dep_drv.clone(), dep_outs.clone()));
        }
    }
    cold
}

/// Collect the exact cold derivations needed to build `root_drv`, stopping at
/// any dependency that is not in `cold_drvs` or whose requested outputs are
/// already available in a store.
fn cold_closure_for_check(
    root_drv: &str,
    graph: &BTreeMap<String, DrvNode>,
    cold_drvs: &BTreeSet<String>,
    available_paths: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut needed = BTreeSet::new();
    if !cold_drvs.contains(root_drv) {
        return needed;
    }
    let mut stack = vec![root_drv.to_owned()];
    while let Some(drv) = stack.pop() {
        if !needed.insert(drv.clone()) {
            continue;
        }
        let Some(node) = graph.get(&drv) else {
            continue;
        };
        for (dep_drv, req_outs) in &node.input_drvs {
            if !cold_drvs.contains(dep_drv) {
                continue;
            }
            if let Some(dep_node) = graph.get(dep_drv)
                && !req_outs.is_empty()
                && req_outs.iter().all(|o| {
                    dep_node
                        .outputs
                        .get(o)
                        .is_some_and(|p| available_paths.contains(p))
                })
            {
                continue;
            }
            stack.push(dep_drv.clone());
        }
    }
    needed
}

/// Topologically sort `shared` derivations (dependencies before dependents),
/// breaking ties lexicographically by derivation path for strict determinism.
fn topo_sort_shared(
    shared: &BTreeSet<String>,
    graph: &BTreeMap<String, DrvNode>,
) -> (Vec<String>, BTreeSet<String>) {
    // Edge dep -> dependent (within `shared`).
    let mut dependents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
    for drv in shared {
        dependents.entry(drv.clone()).or_default();
        indegree.insert(drv.clone(), 0);
    }
    for drv in shared {
        if let Some(node) = graph.get(drv) {
            for dep in node.input_drvs.keys() {
                if shared.contains(dep)
                    && dep != drv
                    && dependents
                        .entry(dep.clone())
                        .or_default()
                        .insert(drv.clone())
                {
                    *indegree.entry(drv.clone()).or_insert(0) += 1;
                }
            }
        }
    }
    // Roots of `shared` are derivations that no other shared derivation depends on.
    let roots: BTreeSet<String> = shared
        .iter()
        .filter(|d| dependents.get(*d).is_none_or(BTreeSet::is_empty))
        .cloned()
        .collect();

    let mut ready: BTreeSet<String> = indegree
        .iter()
        .filter_map(|(d, &deg)| (deg == 0).then_some(d.clone()))
        .collect();
    let mut ordered = Vec::with_capacity(shared.len());
    while let Some(drv) = ready.pop_first() {
        ordered.push(drv.clone());
        if let Some(deps_of_drv) = dependents.get(&drv) {
            for next in deps_of_drv {
                if let Some(deg) = indegree.get_mut(next) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.insert(next.clone());
                    }
                }
            }
        }
    }
    // Fallback if a malformed synthetic graph had a cycle: append remaining in
    // sorted order so nothing is ever dropped.
    if ordered.len() < shared.len() {
        let placed: BTreeSet<String> = ordered.iter().cloned().collect();
        for drv in shared {
            if !placed.contains(drv) {
                ordered.push(drv.clone());
            }
        }
    }
    (ordered, roots)
}

struct ClassifiedChecks {
    checks: Vec<PlannedCheck>,
    check_cold_sets: BTreeMap<String, BTreeSet<String>>,
    cold_consumers: BTreeMap<String, BTreeSet<String>>,
}

fn classify_cached_check(
    name: String,
    out: &EvaluatedOutput,
    drv: String,
    drv_outputs: BTreeMap<String, String>,
    store_facts: &StoreFacts,
) -> PlannedCheck {
    let mut output_cache_sources = BTreeMap::new();
    let mut distinct_sources = BTreeSet::new();
    for (out_name, path) in &drv_outputs {
        let src = if store_facts.local_paths.contains(path) {
            CacheSource::Local
        } else if store_facts.build_store_paths.contains(path) {
            CacheSource::BuildStore
        } else {
            CacheSource::Substituter
        };
        output_cache_sources.insert(out_name.clone(), src);
        distinct_sources.insert(src);
    }
    let cache_source = match distinct_sources.len() {
        0 => None,
        1 => distinct_sources.into_iter().next(),
        _ => Some(CacheSource::Mixed),
    };
    let built_by = drv_outputs
        .values()
        .find_map(|p| store_facts.build_store_provenance.get(p).cloned());
    PlannedCheck {
        name,
        what: out.what.clone(),
        drv,
        outputs: drv_outputs,
        eval_ms: out.eval_ms,
        status: CheckStatus::Cached,
        cache_source,
        output_cache_sources,
        built_by,
        cold_drvs: Vec::new(),
        shared_cold_drvs: Vec::new(),
        leg_cold_drvs: Vec::new(),
        cost: 0,
        assigned_leg: None,
    }
}

fn classify_checks(
    outputs: &[EvaluatedOutput],
    skipped: &BTreeSet<String>,
    graph: &BTreeMap<String, DrvNode>,
    store_facts: &StoreFacts,
    available_paths: &BTreeSet<String>,
) -> ClassifiedChecks {
    let mut checks = Vec::new();
    let mut check_cold_sets = BTreeMap::new();
    let mut cold_consumers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for out in outputs.iter().filter(|o| o.check) {
        let name = out
            .name
            .clone()
            .unwrap_or_else(|| out.what.rsplit('.').next().unwrap_or(&out.what).to_owned());
        let drv = out.drv.clone().unwrap_or_default();
        let drv_outputs = graph
            .get(&drv)
            .map(|n| n.outputs.clone())
            .unwrap_or_default();

        if skipped.contains(&name) {
            checks.push(PlannedCheck {
                name,
                what: out.what.clone(),
                drv,
                outputs: drv_outputs,
                eval_ms: out.eval_ms,
                status: CheckStatus::Skipped,
                cache_source: None,
                output_cache_sources: BTreeMap::new(),
                built_by: None,
                cold_drvs: Vec::new(),
                shared_cold_drvs: Vec::new(),
                leg_cold_drvs: Vec::new(),
                cost: 0,
                assigned_leg: None,
            });
            continue;
        }

        let cold_set = cold_closure_for_check(&drv, graph, &store_facts.cold_drvs, available_paths);
        if cold_set.is_empty() {
            checks.push(classify_cached_check(
                name,
                out,
                drv,
                drv_outputs,
                store_facts,
            ));
        } else {
            for cold_drv in &cold_set {
                cold_consumers
                    .entry(cold_drv.clone())
                    .or_default()
                    .insert(name.clone());
            }
            check_cold_sets.insert(name.clone(), cold_set.clone());
            checks.push(PlannedCheck {
                name,
                what: out.what.clone(),
                drv,
                outputs: drv_outputs,
                eval_ms: out.eval_ms,
                status: CheckStatus::Build,
                cache_source: None,
                output_cache_sources: BTreeMap::new(),
                built_by: None,
                cold_drvs: cold_set.into_iter().collect(),
                shared_cold_drvs: Vec::new(),
                leg_cold_drvs: Vec::new(),
                cost: 0,
                assigned_leg: None,
            });
        }
    }
    checks.sort_by(|a, b| a.name.cmp(&b.name));
    ClassifiedChecks {
        checks,
        check_cold_sets,
        cold_consumers,
    }
}

fn extract_shared_cold(
    cold_consumers: &BTreeMap<String, BTreeSet<String>>,
    graph: &BTreeMap<String, DrvNode>,
) -> (BTreeSet<String>, Vec<SharedColdDrv>) {
    let shared_set: BTreeSet<String> = cold_consumers
        .iter()
        .filter_map(|(drv, users)| (users.len() > 1).then_some(drv.clone()))
        .collect();
    let (shared_ordered, shared_roots) = topo_sort_shared(&shared_set, graph);
    let shared_cold = shared_ordered
        .into_iter()
        .map(|drv| {
            let (name, drv_outputs) = graph
                .get(&drv)
                .map(|n| (n.name.clone(), n.outputs.clone()))
                .unwrap_or_else(|| (builds::name(&drv), BTreeMap::new()));
            let needed_by: Vec<String> = cold_consumers
                .get(&drv)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();
            let is_root = shared_roots.contains(&drv);
            SharedColdDrv {
                drv,
                name,
                outputs: drv_outputs,
                needed_by,
                is_root,
            }
        })
        .collect();
    (shared_set, shared_cold)
}

fn assign_legs(
    checks: &mut [PlannedCheck],
    mut leg_candidates: Vec<usize>,
    max_legs: usize,
) -> Vec<PlannedLeg> {
    let leg_count = leg_candidates.len().min(max_legs);
    if leg_count == 0 {
        return Vec::new();
    }
    // Longest Processing Time first (LPT): heaviest cold checks placed first.
    leg_candidates.sort_by(|&a, &b| {
        checks[b]
            .cost
            .cmp(&checks[a].cost)
            .then_with(|| checks[a].name.cmp(&checks[b].name))
            .then_with(|| checks[a].drv.cmp(&checks[b].drv))
    });

    struct Bucket {
        cost: u64,
        check_indices: Vec<usize>,
    }
    let mut buckets: Vec<Bucket> = (0..leg_count)
        .map(|_| Bucket {
            cost: 0,
            check_indices: Vec::new(),
        })
        .collect();

    for idx in leg_candidates {
        let best = (0..buckets.len())
            .min_by_key(|&b| (buckets[b].cost, buckets[b].check_indices.len(), b))
            .unwrap();
        buckets[best].cost += checks[idx].cost;
        buckets[best].check_indices.push(idx);
    }

    for b in &mut buckets {
        b.check_indices
            .sort_by(|&a, &c| checks[a].name.cmp(&checks[c].name));
    }
    buckets.sort_by(|a, b| {
        b.cost.cmp(&a.cost).then_with(|| {
            let a_first = a
                .check_indices
                .first()
                .map(|&i| checks[i].name.as_str())
                .unwrap_or("");
            let b_first = b
                .check_indices
                .first()
                .map(|&i| checks[i].name.as_str())
                .unwrap_or("");
            a_first.cmp(b_first)
        })
    });

    let mut legs = Vec::with_capacity(buckets.len());
    for (i, bucket) in buckets.into_iter().enumerate() {
        let leg_num = i + 1;
        let mut leg_checks = Vec::with_capacity(bucket.check_indices.len());
        let mut leg_drvs = Vec::with_capacity(bucket.check_indices.len());
        let mut leg_cold: BTreeSet<String> = BTreeSet::new();
        for idx in bucket.check_indices {
            checks[idx].assigned_leg = Some(leg_num);
            leg_checks.push(checks[idx].name.clone());
            leg_drvs.push(checks[idx].drv.clone());
            leg_cold.extend(checks[idx].leg_cold_drvs.iter().cloned());
        }
        legs.push(PlannedLeg {
            leg: leg_num,
            cost: bucket.cost,
            checks: leg_checks,
            drvs: leg_drvs,
            cold_drvs: leg_cold.into_iter().collect(),
        });
    }
    legs
}

/// Defensive check of core invariants: when shared cold extraction is on, no
/// derivation appears in two legs and no shared cold derivation appears in any
/// leg; when off, no shared cold derivations are emitted and every build check
/// has an assigned leg.
fn debug_assert_plan_invariants(
    share_cold: bool,
    shared_set: &BTreeSet<String>,
    shared_cold: &[SharedColdDrv],
    checks: &[PlannedCheck],
    legs: &[PlannedLeg],
) {
    debug_assert!({
        if share_cold {
            let mut seen: BTreeSet<&str> = BTreeSet::new();
            legs.iter().all(|leg| {
                leg.cold_drvs
                    .iter()
                    .all(|d| !shared_set.contains(d) && seen.insert(d.as_str()))
            })
        } else {
            shared_cold.is_empty()
                && checks
                    .iter()
                    .all(|c| c.status != CheckStatus::Build || c.assigned_leg.is_some())
        }
    });
}

/// Compute the complete, deterministic [`GatePlan`] from evaluated outputs,
/// derivation graph, and store facts.
pub fn compute_plan(inputs: PlanInputs) -> Result<GatePlan> {
    if inputs.max_legs == 0 {
        return Err(err("max_legs must be at least 1"));
    }

    let mut unknown_outputs = inputs.unknown_outputs;
    unknown_outputs.sort();
    unknown_outputs.dedup();

    let mut outputs = inputs.outputs;
    outputs.sort_by(|a, b| a.what.cmp(&b.what));

    let mut available_paths: BTreeSet<String> = BTreeSet::new();
    available_paths.extend(inputs.store_facts.local_paths.iter().cloned());
    available_paths.extend(inputs.store_facts.build_store_paths.iter().cloned());
    available_paths.extend(inputs.store_facts.fetched_paths.iter().cloned());

    let ClassifiedChecks {
        mut checks,
        check_cold_sets,
        cold_consumers,
    } = classify_checks(
        &outputs,
        &inputs.skipped,
        &inputs.graph,
        &inputs.store_facts,
        &available_paths,
    );
    let (shared_set, shared_cold) = if inputs.share_cold {
        extract_shared_cold(&cold_consumers, &inputs.graph)
    } else {
        (BTreeSet::new(), Vec::new())
    };

    let mut leg_candidates: Vec<usize> = Vec::new();
    for (idx, check) in checks.iter_mut().enumerate() {
        if check.status != CheckStatus::Build {
            continue;
        }
        let cold_set = check_cold_sets
            .get(&check.name)
            .cloned()
            .unwrap_or_default();
        let (check_shared, check_leg): (Vec<_>, Vec<_>) =
            cold_set.into_iter().partition(|d| shared_set.contains(d));
        check.shared_cold_drvs = check_shared;
        check.cost = check_leg.len() as u64;
        check.leg_cold_drvs = check_leg;
        if !shared_set.contains(&check.drv) {
            leg_candidates.push(idx);
        }
    }

    let legs = assign_legs(&mut checks, leg_candidates, inputs.max_legs);
    debug_assert_plan_invariants(inputs.share_cold, &shared_set, &shared_cold, &checks, &legs);

    let cached_checks = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Cached)
        .count();
    let skipped_checks = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Skipped)
        .count();
    let checks_to_build = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Build)
        .count();
    let leg_derivations_to_build = legs.iter().map(|l| l.drvs.len()).sum();
    let nothing_to_build = checks_to_build == 0 && shared_cold.is_empty() && legs.is_empty();

    let summary = PlanSummary {
        total_outputs: outputs.len(),
        total_checks: checks.len(),
        cached_checks,
        skipped_checks,
        checks_to_build,
        shared_cold_drvs: shared_cold.len(),
        leg_derivations_to_build,
        leg_count: legs.len(),
        nothing_to_build,
    };

    Ok(GatePlan {
        contract: CONTRACT.to_owned(),
        tree: inputs.tree,
        system: inputs.system,
        eval_apart: inputs.eval_apart,
        max_legs: inputs.max_legs,
        store: inputs.store,
        timing: inputs.timing,
        disk: None,
        unknown_outputs,
        outputs,
        checks,
        shared_cold,
        legs,
        summary,
    })
}
