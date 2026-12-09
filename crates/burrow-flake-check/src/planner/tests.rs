use super::graph::{
    DrvNode, PlanInputs, StoreFacts, compute_cold_drvs, compute_plan, parse_derivations,
    parse_dry_run,
};
use super::nix::{
    Provenance, is_missing_path_error, local_query_candidates, parse_narinfo_provenance,
    parse_path_info_present, parse_provenance_json, query_path_info_with, store_path_hash,
};
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn drv(name: &str) -> String {
    format!("/nix/store/{:0>32}-{name}.drv", name.len())
}

fn out(name: &str) -> String {
    format!("/nix/store/{:a>32}-{name}", name.len())
}

fn node(name: &str, deps: &[&str]) -> (String, DrvNode) {
    let path = drv(name);
    let mut outputs = BTreeMap::new();
    outputs.insert("out".to_owned(), out(name));
    let mut input_drvs = BTreeMap::new();
    for dep in deps {
        input_drvs.insert(drv(dep), vec!["out".to_owned()]);
    }
    (
        path.clone(),
        DrvNode {
            path,
            name: name.to_owned(),
            outputs,
            input_drvs,
        },
    )
}

fn check_out(name: &str, eval_ms: u64) -> EvaluatedOutput {
    EvaluatedOutput {
        what: format!("checks.x86_64-linux.{name}"),
        check: true,
        name: Some(name.to_owned()),
        nixos: false,
        drv: Some(drv(name)),
        eval_ms,
    }
}

fn base_inputs(
    outputs: Vec<EvaluatedOutput>,
    graph: BTreeMap<String, DrvNode>,
    store_facts: StoreFacts,
    max_legs: usize,
) -> PlanInputs {
    PlanInputs {
        tree: TreeIdentity {
            git_tree: Some("a".repeat(40)),
            git_commit: Some("b".repeat(40)),
            dirty: false,
            flake_subpath: String::new(),
        },
        system: "x86_64-linux".to_owned(),
        eval_apart: true,
        max_legs,
        share_cold: true,
        store: StoreInfo {
            store_dir: "/nix/store".to_owned(),
            build_store: Some("https://builds.example/builds".to_owned()),
            build_store_public_key: Some("builds-1:abc".to_owned()),
            substituters: vec![
                "https://cache.nixos.org".to_owned(),
                "https://builds.example/builds".to_owned(),
            ],
        },
        timing: PlanTiming {
            discovery_ms: 12,
            eval_ms: 85,
            eval_outputs_sum_ms: outputs.iter().map(|o| o.eval_ms).sum(),
            store_query_ms: 34,
            total_ms: 119,
            build_ms: None,
            queue_wait_ms: None,
        },
        unknown_outputs: Vec::new(),
        outputs,
        skipped: BTreeSet::new(),
        graph,
        store_facts,
    }
}

#[test]
fn all_cached_plans_zero_builds_and_zero_legs_with_provenance() {
    let graph: BTreeMap<_, _> = [node("crate-a", &[]), node("crate-b", &[])]
        .into_iter()
        .collect();
    let mut facts = StoreFacts::default();
    facts.local_paths.insert(out("crate-a"));
    facts.build_store_paths.insert(out("crate-b"));
    facts.fetched_paths.insert(out("crate-b"));
    facts.build_store_provenance.insert(
        out("crate-b"),
        "https://github.com/owner/repo/actions/runs/99".to_owned(),
    );

    let plan = compute_plan(base_inputs(
        vec![check_out("crate-a", 15), check_out("crate-b", 22)],
        graph,
        facts,
        12,
    ))
    .unwrap();

    assert!(plan.summary.nothing_to_build);
    assert_eq!(plan.summary.cached_checks, 2);
    assert_eq!(plan.summary.checks_to_build, 0);
    assert_eq!(plan.summary.shared_cold_drvs, 0);
    assert_eq!(plan.summary.leg_count, 0);
    assert!(plan.legs.is_empty());
    assert!(plan.shared_cold.is_empty());

    assert_eq!(plan.checks[0].status, CheckStatus::Cached);
    assert_eq!(plan.checks[0].cache_source, Some(CacheSource::Local));
    assert_eq!(plan.checks[0].built_by, None);
    assert_eq!(plan.checks[0].eval_ms, 15);

    assert_eq!(plan.checks[1].status, CheckStatus::Cached);
    assert_eq!(plan.checks[1].cache_source, Some(CacheSource::BuildStore));
    assert_eq!(
        plan.checks[1].built_by.as_deref(),
        Some("https://github.com/owner/repo/actions/runs/99")
    );
    assert_eq!(plan.checks[1].eval_ms, 22);

    assert_eq!(plan.timing.eval_ms, 85);
    assert_eq!(plan.timing.eval_outputs_sum_ms, 37);
    assert_eq!(plan.timing.build_ms, None);
    assert_eq!(plan.timing.queue_wait_ms, None);
}

#[test]
fn changing_one_crate_plans_exactly_one_leg() {
    let graph: BTreeMap<_, _> = [
        node("unchanged-1", &[]),
        node("unchanged-2", &[]),
        node("changed-dep", &[]),
        node("changed-crate", &["changed-dep"]),
    ]
    .into_iter()
    .collect();
    let available: BTreeSet<String> = [out("unchanged-1"), out("unchanged-2")]
        .into_iter()
        .collect();
    let cold_drvs = compute_cold_drvs(
        &graph,
        &[drv("unchanged-1"), drv("unchanged-2"), drv("changed-crate")],
        &available,
    );
    let facts = StoreFacts {
        build_store_paths: available.clone(),
        fetched_paths: available,
        cold_drvs,
        ..StoreFacts::default()
    };

    let plan = compute_plan(base_inputs(
        vec![
            check_out("unchanged-1", 10),
            check_out("unchanged-2", 11),
            check_out("changed-crate", 19),
        ],
        graph,
        facts,
        32,
    ))
    .unwrap();

    assert!(!plan.summary.nothing_to_build);
    assert_eq!(plan.summary.cached_checks, 2);
    assert_eq!(plan.summary.checks_to_build, 1);
    assert_eq!(plan.summary.leg_count, 1);
    assert!(plan.shared_cold.is_empty());
    assert_eq!(plan.legs.len(), 1);
    assert_eq!(plan.legs[0].leg, 1);
    assert_eq!(plan.legs[0].checks, ["changed-crate"]);
    assert_eq!(plan.legs[0].drvs, [drv("changed-crate")]);
    assert_eq!(plan.legs[0].cost, 2);
    let mut expected_cold = vec![drv("changed-crate"), drv("changed-dep")];
    expected_cold.sort();
    assert_eq!(plan.legs[0].cold_drvs, expected_cold);
}

#[test]
fn shared_cold_deps_assigned_only_to_plan_and_excluded_from_legs() {
    // base-shared -> mid-shared -> {check-a (+ a-only), check-b (+ b-only)}
    let graph: BTreeMap<_, _> = [
        node("base-shared", &[]),
        node("mid-shared", &["base-shared"]),
        node("a-only", &[]),
        node("b-only", &[]),
        node("check-a", &["mid-shared", "a-only"]),
        node("check-b", &["mid-shared", "b-only"]),
    ]
    .into_iter()
    .collect();
    let cold_drvs = compute_cold_drvs(&graph, &[drv("check-a"), drv("check-b")], &BTreeSet::new());
    let facts = StoreFacts {
        cold_drvs,
        ..StoreFacts::default()
    };

    let plan = compute_plan(base_inputs(
        vec![check_out("check-a", 12), check_out("check-b", 14)],
        graph,
        facts,
        4,
    ))
    .unwrap();

    // Topological order: base-shared before mid-shared; only mid-shared is a root.
    let shared_paths: Vec<&str> = plan.shared_cold.iter().map(|s| s.drv.as_str()).collect();
    assert_eq!(shared_paths, [drv("base-shared"), drv("mid-shared")]);
    assert!(!plan.shared_cold[0].is_root);
    assert!(plan.shared_cold[1].is_root);
    assert_eq!(plan.shared_cold[1].needed_by, ["check-a", "check-b"]);

    // No leg builds any shared cold derivation, and legs are disjoint.
    assert_eq!(plan.legs.len(), 2);
    let mut seen_leg_cold: BTreeSet<&str> = BTreeSet::new();
    for leg in &plan.legs {
        for d in &leg.cold_drvs {
            assert!(
                !shared_paths.contains(&d.as_str()),
                "shared cold dep {d} leaked into leg {}",
                leg.leg
            );
            assert!(seen_leg_cold.insert(d.as_str()), "duplicate cold drv {d}");
        }
    }

    // Each check records its full cold_drvs, its shared subset, and its leg-only subset.
    let ca = plan.checks.iter().find(|c| c.name == "check-a").unwrap();
    assert_eq!(ca.cold_drvs.len(), 4);
    let mut expected_shared = vec![drv("base-shared"), drv("mid-shared")];
    expected_shared.sort();
    assert_eq!(ca.shared_cold_drvs, expected_shared);
    let mut expected_leg = vec![drv("a-only"), drv("check-a")];
    expected_leg.sort();
    assert_eq!(ca.leg_cold_drvs, expected_leg);
    assert_eq!(ca.cost, 2);
}

#[test]
fn cost_based_share_out_balances_legs_and_respects_dynamic_max_legs_caps() {
    // 4 checks with unequal cold counts: heavy=6, med1=4, med2=3, light=1.
    let mut graph = BTreeMap::new();
    for (name, extra_deps) in [("heavy", 5), ("med1", 3), ("med2", 2), ("light", 0)] {
        let mut dep_names = Vec::new();
        for i in 0..extra_deps {
            let dn = format!("{name}-d{i}");
            let (p, n) = node(&dn, &[]);
            graph.insert(p, n);
            dep_names.push(dn);
        }
        let dep_refs: Vec<&str> = dep_names.iter().map(String::as_str).collect();
        let (p, n) = node(name, &dep_refs);
        graph.insert(p, n);
    }
    let check_names = ["heavy", "med1", "med2", "light"];
    let check_drvs: Vec<String> = check_names.iter().map(|n| drv(n)).collect();
    let cold_drvs = compute_cold_drvs(&graph, &check_drvs, &BTreeSet::new());
    let outputs: Vec<EvaluatedOutput> = check_names.iter().map(|n| check_out(n, 5)).collect();

    // Cap = 2: LPT puts heavy(6)+light(1)=7 on one leg and med1(4)+med2(3)=7 on the other.
    let plan2 = compute_plan(base_inputs(
        outputs.clone(),
        graph.clone(),
        StoreFacts {
            cold_drvs: cold_drvs.clone(),
            ..StoreFacts::default()
        },
        2,
    ))
    .unwrap();
    assert_eq!(plan2.legs.len(), 2);
    assert_eq!(plan2.legs[0].cost, 7);
    assert_eq!(plan2.legs[1].cost, 7);
    let mut all_assigned: BTreeSet<&str> = BTreeSet::new();
    for leg in &plan2.legs {
        for d in &leg.drvs {
            assert!(all_assigned.insert(d.as_str()), "duplicate drv {d}");
        }
    }
    assert_eq!(all_assigned.len(), 4);

    // Cap = 40 (large cap): emits min(4, 40) = 4 legs.
    let plan40 = compute_plan(base_inputs(
        outputs,
        graph,
        StoreFacts {
            cold_drvs,
            ..StoreFacts::default()
        },
        40,
    ))
    .unwrap();
    assert_eq!(plan40.legs.len(), 4);

    // 45 checks with cap = 40 -> emits min(45, 40) = 40 legs, all disjoint.
    let mut big_graph = BTreeMap::new();
    let mut big_outputs = Vec::new();
    let mut big_drvs = Vec::new();
    for i in 0..45 {
        let name = format!("crate-{i:02}");
        let (p, n) = node(&name, &[]);
        big_drvs.push(p.clone());
        big_graph.insert(p, n);
        big_outputs.push(check_out(&name, 3));
    }
    let big_cold = compute_cold_drvs(&big_graph, &big_drvs, &BTreeSet::new());
    let big_plan = compute_plan(base_inputs(
        big_outputs,
        big_graph,
        StoreFacts {
            cold_drvs: big_cold,
            ..StoreFacts::default()
        },
        40,
    ))
    .unwrap();
    assert_eq!(big_plan.legs.len(), 40);
    assert_eq!(big_plan.summary.leg_derivations_to_build, 45);
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for leg in &big_plan.legs {
        assert!(!leg.drvs.is_empty());
        for d in &leg.drvs {
            assert!(seen.insert(d.as_str()));
        }
    }
    assert_eq!(seen.len(), 45);
}

#[test]
fn duplicate_check_drvs_are_deduplicated_into_shared_cold_and_never_split() {
    let shared_path = drv("identical-check");
    let (_, n) = node("identical-check", &[]);
    let graph: BTreeMap<_, _> = [(shared_path.clone(), n)].into_iter().collect();
    let outputs = vec![
        EvaluatedOutput {
            what: "checks.x86_64-linux.alias-a".to_owned(),
            check: true,
            name: Some("alias-a".to_owned()),
            nixos: false,
            drv: Some(shared_path.clone()),
            eval_ms: 4,
        },
        EvaluatedOutput {
            what: "checks.x86_64-linux.alias-b".to_owned(),
            check: true,
            name: Some("alias-b".to_owned()),
            nixos: false,
            drv: Some(shared_path.clone()),
            eval_ms: 5,
        },
    ];
    let cold_drvs = BTreeSet::from([shared_path.clone()]);
    let plan = compute_plan(base_inputs(
        outputs,
        graph,
        StoreFacts {
            cold_drvs,
            ..StoreFacts::default()
        },
        8,
    ))
    .unwrap();

    assert_eq!(plan.shared_cold.len(), 1);
    assert_eq!(plan.shared_cold[0].drv, shared_path);
    assert_eq!(plan.shared_cold[0].needed_by, ["alias-a", "alias-b"]);
    assert!(plan.legs.is_empty());
    assert_eq!(plan.checks[0].assigned_leg, None);
    assert_eq!(plan.checks[1].assigned_leg, None);
}

#[test]
fn canonical_json_and_sha256_digest_verify_and_detect_tampering() {
    let graph: BTreeMap<_, _> = [node("a", &[])].into_iter().collect();
    let cold = compute_cold_drvs(&graph, &[drv("a")], &BTreeSet::new());
    let plan = compute_plan(base_inputs(
        vec![check_out("a", 7)],
        graph,
        StoreFacts {
            cold_drvs: cold,
            ..StoreFacts::default()
        },
        4,
    ))
    .unwrap();

    let bytes1 = canonical_json(&plan).unwrap();
    let bytes2 = canonical_json(&plan).unwrap();
    assert_eq!(bytes1, bytes2);
    let digest = plan_digest(&bytes1);
    assert_eq!(digest.len(), 64);

    // Top-level keys are strictly sorted lexicographically in canonical JSON.
    let text = std::str::from_utf8(&bytes1).unwrap();
    assert!(text.starts_with(r#"{"checks":"#), "got {text}");

    let verified = verify_plan(&bytes1, &format!("sha256:{digest}")).unwrap();
    assert_eq!(verified, plan);

    // Tampering with tree identity or derivation fails digest verification.
    let mut tampered = plan.clone();
    tampered.tree.git_tree = Some("f".repeat(40));
    let tampered_bytes = canonical_json(&tampered).unwrap();
    assert!(verify_plan(&tampered_bytes, &digest).is_err());
}

#[test]
fn cli_parsing_respects_burrow_max_legs_and_flags() {
    let env_map = |k: &str| match k {
        "BURROW_MAX_LEGS" => Some("40".to_owned()),
        "SKIP" => Some("agents vm".to_owned()),
        "BUILDS_SUBSTITUTER" => Some("https://builds.example/builds/?trusted=true".to_owned()),
        _ => None,
    };
    let opts = parse_args(&[], env_map).unwrap().unwrap();
    assert_eq!(opts.max_legs, 40);
    assert_eq!(
        opts.skip,
        BTreeSet::from(["agents".to_owned(), "vm".to_owned()])
    );
    assert_eq!(
        opts.build_store.as_deref(),
        Some("https://builds.example/builds/?trusted=true")
    );

    // Explicit --max-legs and --build-store override env and preserve query options.
    let cli_args: Vec<String> = [
        "--max-legs",
        "64",
        "--flake",
        "/tmp/repo",
        "--build-store",
        "https://cache.example/store?priority=30&trusted=true",
        "--status-out",
        "/tmp/plan.status",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let opts = parse_args(&cli_args, env_map).unwrap().unwrap();
    assert_eq!(opts.max_legs, 64);
    assert_eq!(opts.flake, PathBuf::from("/tmp/repo"));
    assert_eq!(
        opts.build_store.as_deref(),
        Some("https://cache.example/store?priority=30&trusted=true")
    );
    assert_eq!(opts.status_out, Some(PathBuf::from("/tmp/plan.status")));

    // Zero max_legs is rejected.
    let bad: Vec<String> = ["--max-legs", "0"].into_iter().map(str::to_owned).collect();
    assert!(parse_args(&bad, |_| None).is_err());
}

#[test]
fn parses_both_derivation_show_formats_dry_run_path_info_and_provenance() {
    let v4 = br#"{
        "version": 4,
        "derivations": {
            "aaa-top.drv": {
                "name": "top",
                "outputs": {"out": {"path": "bbb-top"}},
                "inputs": {"drvs": {"ccc-dep.drv": {"outputs": ["out"]}}}
            },
            "ccc-dep.drv": {
                "name": "dep",
                "outputs": {"out": {"path": "ddd-dep"}},
                "inputs": {"drvs": {}}
            }
        }
    }"#;
    let g4 = parse_derivations(v4, "/custom/store").unwrap();
    assert_eq!(
        g4["/custom/store/aaa-top.drv"].outputs["out"],
        "/custom/store/bbb-top"
    );
    assert_eq!(
        g4["/custom/store/aaa-top.drv"].input_drvs["/custom/store/ccc-dep.drv"],
        ["out"]
    );

    let flat = br#"{
        "/nix/store/aaa-top.drv": {
            "outputs": {"out": {"path": "/nix/store/bbb-top"}},
            "inputDrvs": {"/nix/store/ccc-dep.drv": ["out"]}
        }
    }"#;
    let g_flat = parse_derivations(flat, "/nix/store").unwrap();
    assert_eq!(
        g_flat["/nix/store/aaa-top.drv"].outputs["out"],
        "/nix/store/bbb-top"
    );

    let dry = parse_dry_run(
        "these 2 derivations will be built:\n  /nix/store/a.drv\n  /nix/store/b.drv\nthese 1 paths will be fetched:\n  /nix/store/c-out\n",
    );
    assert_eq!(
        dry.to_build,
        BTreeSet::from(["/nix/store/a.drv".to_owned(), "/nix/store/b.drv".to_owned()])
    );
    assert_eq!(
        dry.to_fetch,
        BTreeSet::from(["/nix/store/c-out".to_owned()])
    );

    let pi = parse_path_info_present(
        br#"{"storeDir": "/tmp/s", "info": {"aaa-ok": {"narSize": 10}, "bbb-miss": null}}"#,
        "/nix/store",
    )
    .unwrap();
    assert_eq!(pi, BTreeSet::from(["/tmp/s/aaa-ok".to_owned()]));

    assert_eq!(
        store_path_hash("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-foo"),
        Some("0123456789abcdfghijklmnpqrsvwxyz")
    );
    assert_eq!(
        parse_provenance_json(br#"{"run": "https://github.com/o/r/actions/runs/7"}"#).as_deref(),
        Some("https://github.com/o/r/actions/runs/7")
    );
    assert_eq!(
        parse_narinfo_provenance("StorePath: /nix/store/x\nBuiltBy: run-42\n").as_deref(),
        Some("run-42")
    );
}

#[test]
fn cached_intermediate_stops_cold_traversal_and_does_not_mark_cold_leaf_shared() {
    // check-a -> cached-mid -> cold-leaf; check-b -> cold-leaf.
    // Because cached-mid is already cached, check-a never needs cold-leaf, so
    // cold-leaf is NOT shared and belongs only to check-b's leg.
    let graph: BTreeMap<_, _> = [
        node("cold-leaf", &[]),
        node("cached-mid", &["cold-leaf"]),
        node("check-a", &["cached-mid"]),
        node("check-b", &["cold-leaf"]),
    ]
    .into_iter()
    .collect();
    let available = BTreeSet::from([out("cached-mid")]);
    let cold_drvs = compute_cold_drvs(&graph, &[drv("check-a"), drv("check-b")], &available);
    assert!(!cold_drvs.contains(&drv("cached-mid")));
    assert!(cold_drvs.contains(&drv("cold-leaf")));

    let plan = compute_plan(base_inputs(
        vec![check_out("check-a", 5), check_out("check-b", 6)],
        graph,
        StoreFacts {
            build_store_paths: available.clone(),
            fetched_paths: available,
            cold_drvs,
            ..StoreFacts::default()
        },
        4,
    ))
    .unwrap();

    assert!(plan.shared_cold.is_empty(), "{:?}", plan.shared_cold);
    let ca = plan.checks.iter().find(|c| c.name == "check-a").unwrap();
    let cb = plan.checks.iter().find(|c| c.name == "check-b").unwrap();
    assert_eq!(ca.cold_drvs, [drv("check-a")]);
    assert_eq!(ca.cost, 1);
    assert_eq!(cb.cost, 2);
    assert!(cb.cold_drvs.contains(&drv("cold-leaf")));
}

#[test]
fn skipped_checks_are_excluded_from_builds_and_legs() {
    let graph: BTreeMap<_, _> = [node("cached-ok", &[]), node("agents", &[])]
        .into_iter()
        .collect();
    let mut facts = StoreFacts::default();
    facts.local_paths.insert(out("cached-ok"));
    facts.cold_drvs.insert(drv("agents"));

    let mut inputs = base_inputs(
        vec![check_out("cached-ok", 8), check_out("agents", 9)],
        graph,
        facts,
        4,
    );
    inputs.skipped.insert("agents".to_owned());

    let plan = compute_plan(inputs).unwrap();
    assert!(plan.summary.nothing_to_build);
    assert_eq!(plan.summary.cached_checks, 1);
    assert_eq!(plan.summary.skipped_checks, 1);
    assert_eq!(plan.summary.checks_to_build, 0);
    assert!(plan.legs.is_empty());
    let agents = plan.checks.iter().find(|c| c.name == "agents").unwrap();
    assert_eq!(agents.status, CheckStatus::Skipped);
    assert_eq!(agents.assigned_leg, None);
}

#[test]
fn local_query_skips_cold_and_fetched_outputs_and_path_info_tolerates_nix_236_errors() {
    use super::graph::DryRunPlan;

    // Single-output cold drv + fetched drv are skipped; local drv and
    // multi-output cold drv (one output may still be local) stay candidates.
    let mut graph: BTreeMap<_, _> = [
        node("cold-single", &[]),
        node("fetched-dep", &[]),
        node("local-hit", &[]),
    ]
    .into_iter()
    .collect();
    let multi_path = drv("cold-multi");
    graph.insert(
        multi_path.clone(),
        DrvNode {
            path: multi_path.clone(),
            name: "cold-multi".to_owned(),
            outputs: BTreeMap::from([
                ("out".to_owned(), out("cold-multi-out")),
                ("dev".to_owned(), out("cold-multi-dev")),
            ]),
            input_drvs: BTreeMap::new(),
        },
    );
    let dry = DryRunPlan {
        to_build: BTreeSet::from([drv("cold-single"), multi_path]),
        to_fetch: BTreeSet::from([out("fetched-dep")]),
    };
    let candidates = local_query_candidates(&graph, &dry);
    assert!(!candidates.contains(&out("cold-single")));
    assert!(!candidates.contains(&out("fetched-dep")));
    assert!(candidates.contains(&out("local-hit")));
    assert!(candidates.contains(&out("cold-multi-out")));
    assert!(candidates.contains(&out("cold-multi-dev")));

    // Simulate Nix 2.36 `nix path-info` failing with exit 1 and no JSON
    // whenever any requested path in the batch does not exist.
    let existing = BTreeSet::from([out("p1"), out("p3")]);
    let asked = vec![out("p1"), out("miss1"), out("p3"), out("miss2")];
    let found = query_path_info_with(&asked, "/nix/store", &mut |chunk| {
        if let Some(missing) = chunk.iter().find(|p| !existing.contains(*p)) {
            return Ok((
                false,
                Vec::new(),
                format!("error: path '{missing}' is not valid\n"),
            ));
        }
        let mut info = serde_json::Map::new();
        for p in chunk {
            let base = p.rsplit('/').next().unwrap();
            info.insert(base.to_owned(), serde_json::json!({"narSize": 10}));
        }
        let json = serde_json::json!({"storeDir": "/nix/store", "info": info});
        Ok((true, serde_json::to_vec(&json).unwrap(), String::new()))
    })
    .unwrap();
    assert_eq!(found, existing);

    // Genuine infrastructure failures still return Err.
    assert!(is_missing_path_error(
        "error: path '/nix/store/x' is not valid"
    ));
    assert!(!is_missing_path_error(
        "error: cannot connect to socket at '/nix/var/nix/daemon-socket/socket'"
    ));
    assert!(!is_missing_path_error(
        "error: unable to download 'https://builds.example/x.narinfo': HTTP error 503"
    ));
    let infra_err = query_path_info_with(&[out("p1")], "/nix/store", &mut |_| {
        Ok((
            false,
            Vec::new(),
            "error: cannot connect to daemon socket".to_owned(),
        ))
    });
    assert!(infra_err.is_err());
}

#[test]
fn multi_output_check_split_between_local_and_build_store_is_mixed_not_substituter() {
    let multi_drv = drv("multi-check");
    let mut graph = BTreeMap::new();
    graph.insert(
        multi_drv.clone(),
        DrvNode {
            path: multi_drv,
            name: "multi-check".to_owned(),
            outputs: BTreeMap::from([
                ("out".to_owned(), out("multi-out")),
                ("dev".to_owned(), out("multi-dev")),
            ]),
            input_drvs: BTreeMap::new(),
        },
    );
    let mut facts = StoreFacts::default();
    facts.local_paths.insert(out("multi-out"));
    facts.build_store_paths.insert(out("multi-dev"));
    facts.fetched_paths.insert(out("multi-dev"));
    facts.build_store_provenance.insert(
        out("multi-dev"),
        "https://github.com/owner/repo/actions/runs/77".to_owned(),
    );

    let plan = compute_plan(base_inputs(
        vec![check_out("multi-check", 9)],
        graph,
        facts,
        4,
    ))
    .unwrap();
    assert!(plan.summary.nothing_to_build);
    let check = &plan.checks[0];
    assert_eq!(check.status, CheckStatus::Cached);
    assert_eq!(check.cache_source, Some(CacheSource::Mixed));
    assert_eq!(
        check.output_cache_sources,
        BTreeMap::from([
            ("dev".to_owned(), CacheSource::BuildStore),
            ("out".to_owned(), CacheSource::Local),
        ])
    );
    assert_eq!(
        check.built_by.as_deref(),
        Some("https://github.com/owner/repo/actions/runs/77")
    );
}

#[test]
fn no_shared_cold_assigns_every_build_check_to_a_leg() {
    let shared_dep = node("shared-dep", &[]);
    let alias_drv = drv("alias-check");
    let graph: BTreeMap<_, _> = [
        shared_dep,
        node("a", &["shared-dep"]),
        node("b", &["shared-dep"]),
        node("alias-check", &[]),
    ]
    .into_iter()
    .collect();
    let mut facts = StoreFacts::default();
    for name in ["shared-dep", "a", "b", "alias-check"] {
        facts.cold_drvs.insert(drv(name));
    }
    let outputs = vec![
        check_out("a", 10),
        check_out("b", 12),
        EvaluatedOutput {
            what: "checks.x86_64-linux.alias1".to_owned(),
            check: true,
            name: Some("alias1".to_owned()),
            nixos: false,
            drv: Some(alias_drv.clone()),
            eval_ms: 5,
        },
        EvaluatedOutput {
            what: "checks.x86_64-linux.alias2".to_owned(),
            check: true,
            name: Some("alias2".to_owned()),
            nixos: false,
            drv: Some(alias_drv),
            eval_ms: 5,
        },
    ];

    let mut inputs = base_inputs(outputs, graph, facts, 4);
    inputs.share_cold = false;
    let plan = compute_plan(inputs).unwrap();

    assert!(plan.shared_cold.is_empty());
    assert_eq!(plan.summary.shared_cold_drvs, 0);
    assert_eq!(plan.summary.checks_to_build, 4);
    assert_eq!(plan.summary.leg_derivations_to_build, 4);
    for c in &plan.checks {
        assert_eq!(c.status, CheckStatus::Build);
        assert!(c.shared_cold_drvs.is_empty(), "{}", c.name);
        assert!(c.assigned_leg.is_some(), "{}", c.name);
    }

    let opts = parse_args(&["--no-shared-cold".to_owned()], |_| None)
        .unwrap()
        .unwrap();
    assert!(!opts.share_cold);
    let default_opts = parse_args(&[], |_| None).unwrap().unwrap();
    assert!(default_opts.share_cold);
}

/// A build store over HTTP that keeps each connection open for the next
/// request, as an HTTP/1.1 server does: its URL, and how many connections
/// it took and requests it answered.
struct KeepAliveStore {
    url: String,
    connections: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
}

fn serve(conn: TcpStream, files: &BTreeMap<String, String>, requests: &AtomicUsize) {
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut conn = conn;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                break;
            }
        }
        requests.fetch_add(1, Ordering::SeqCst);
        let (status, body) = match path.strip_prefix("/store/").and_then(|f| files.get(f)) {
            Some(body) => ("200 OK", body.as_str()),
            None => ("404 Not Found", "no such file"),
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        if conn.write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}

fn keep_alive_store(files: BTreeMap<String, String>) -> KeepAliveStore {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/store", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let (took, answered) = (connections.clone(), requests.clone());
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { return };
            took.fetch_add(1, Ordering::SeqCst);
            let (files, answered) = (files.clone(), answered.clone());
            std::thread::spawn(move || serve(conn, &files, &answered));
        }
    });
    KeepAliveStore {
        url,
        connections,
        requests,
    }
}

/// Provenance asks an HTTP build store about every path through one agent:
/// one connection for every file it asks for, kept open between them, where
/// a curl for each file opened one each. A path with no provenance file
/// falls back to its narinfo, and one with neither, or a 404, has none.
#[test]
fn provenance_asks_every_path_over_one_connection() {
    let (a, b, c) = ("a".repeat(32), "b".repeat(32), "c".repeat(32));
    let files = BTreeMap::from([
        (
            format!("{a}.provenance.json"),
            r#"{"run": "https://github.com/o/r/actions/runs/1"}"#.to_owned(),
        ),
        (
            format!("{b}.narinfo"),
            format!("StorePath: /nix/store/{b}-b\nBuiltBy: run-b\n"),
        ),
    ]);
    let store = keep_alive_store(files);
    // The URL as a caller gives it: its query and trailing slash aren't the
    // files' path.
    let p = Provenance::new(&format!("{}/?priority=40", store.url));
    assert_eq!(
        p.query(&format!("/nix/store/{a}-a")).as_deref(),
        Some("https://github.com/o/r/actions/runs/1")
    );
    assert_eq!(
        p.query(&format!("/nix/store/{b}-b")).as_deref(),
        Some("run-b")
    );
    assert_eq!(p.query(&format!("/nix/store/{c}-c")), None);
    assert_eq!(p.query("/nix/store/not-a-store-path"), None);
    // a's provenance file; b's and its narinfo; c's two 404s.
    assert_eq!(store.requests.load(Ordering::SeqCst), 5);
    assert_eq!(store.connections.load(Ordering::SeqCst), 1);
}

/// A `file://` store's metadata is read from its directory, and an
/// unreachable store has none.
#[test]
fn provenance_reads_a_file_store_and_tolerates_no_answer() {
    let dir = tempfile::tempdir().unwrap();
    let h = "d".repeat(32);
    fs::write(
        dir.path().join(format!("{h}.narinfo")),
        "StorePath: /nix/store/x\nBurrow-Run: run-d\n",
    )
    .unwrap();
    let p = Provenance::new(&format!("file://{}/", dir.path().display()));
    assert_eq!(
        p.query(&format!("/nix/store/{h}-d")).as_deref(),
        Some("run-d")
    );
    assert_eq!(p.query(&format!("/nix/store/{}-e", "e".repeat(32))), None);
    // Nothing listens on a port just freed.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let gone = Provenance::new(&format!("http://127.0.0.1:{port}"));
    assert_eq!(gone.query(&format!("/nix/store/{h}-d")), None);
}
