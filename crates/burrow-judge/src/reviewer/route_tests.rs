use super::*;
use burrow_settings::meter::{FRESH, Window};
use burrow_settings::resolve::parity::{self, CASES, ENGINES};
use burrow_settings::roles::{Hop, Offer, Route};
use std::path::PathBuf;

/// Settings where every role takes ROUTE, and its engines offer nothing of
/// their own: each runs at its own model and effort.
fn routed(first: &str, hops: &[(f64, &str)]) -> InForce {
    let route = Route {
        engine: first.to_owned(),
        over: hops
            .iter()
            .map(|(pct, engine)| Hop {
                pct: *pct,
                engine: (*engine).to_owned(),
            })
            .collect(),
    };
    InForce {
        offers: route
            .engines()
            .map(|e| (e.to_owned(), Offer::default()))
            .collect(),
        roles: BTreeMap::from([("*".into(), route)]),
        models: BTreeMap::new(),
        plugin_models: BTreeMap::new(),
        removed_fallbacks: BTreeMap::new(),
    }
}

/// The engine a look starts on, and moves on to after the engines in TRIED
/// refused it, by the live meters.
fn on(in_force: &InForce, live: &LiveMeters<'_>, tried: &[String]) -> Option<String> {
    let units: BTreeMap<String, ()> = live.engines.keys().map(|e| (e.clone(), ())).collect();
    pick(
        in_force,
        "review",
        "acme/widget",
        tried,
        live,
        live.engines,
        &units,
    )
    .unwrap()
    .map(|r| r.engine)
}

fn write_meter(
    dir: &Path,
    engine: &str,
    used: f64,
    credits: bool,
    requested_at: f64,
    read_at: f64,
) {
    fs::create_dir_all(dir).unwrap();
    Snapshot {
        windows: BTreeMap::from([(
            "five_hour".to_owned(),
            Window {
                used,
                resets_at: read_at + 3600.0,
            },
        )]),
        credits,
        read_at,
        requested_at: Some(requested_at),
    }
    .record(dir, engine)
    .unwrap();
}

fn dummy_engine(name: &str) -> EngineConfig {
    EngineConfig {
        plugin: PathBuf::from(format!("/bin/{name}")),
        unit: format!("autoland-reviewer-look-{name}"),
        credential: format!("reviewer-login-{name}"),
        credential_env: "CRED".into(),
        hosts: vec!["api.example.com".into()],
    }
}

/// Every case the one resolver's table holds, through the look's own entry
/// point: the reviewer takes no pin.
#[test]
fn a_look_resolves_every_parity_case_as_the_one_resolver_does() {
    let engines: BTreeMap<String, EngineConfig> = ENGINES
        .iter()
        .map(|e| ((*e).to_owned(), dummy_engine(e)))
        .collect();
    let units: BTreeMap<String, ()> = ENGINES.iter().map(|e| ((*e).to_owned(), ())).collect();
    let mut ran = 0;
    for case in CASES.iter().filter(|c| c.pin.is_none()) {
        let dir = tempfile::tempdir().unwrap();
        let in_force = parity::config(dir.path(), case.lines).roles().unwrap();
        let repo = case.repo.unwrap_or("other/repo");
        let got = pick(
            &in_force,
            case.role,
            repo,
            &[],
            &case.holds,
            &engines,
            &units,
        )
        .unwrap_or_else(|e| panic!("{}: {e}", case.name))
        .unwrap();
        assert_eq!(
            (
                got.engine.as_str(),
                got.model.as_deref(),
                got.effort.as_deref()
            ),
            (case.engine, case.model, case.effort),
            "{}",
            case.name
        );
        assert_eq!(got.config, dummy_engine(case.engine), "{}", case.name);
        ran += 1;
    }
    assert!(ran >= 15, "{ran}");
}

/// A look refused for usage moves on by its own order
/// (`burrow_settings::resolve`'s tests hold it, burrow#2025), and gives up
/// once nothing it hasn't tried may take it.
#[test]
fn a_refused_look_moves_on_and_gives_up_when_nothing_is_left() {
    let tmp = tempfile::tempdir().unwrap();
    let engines = BTreeMap::from([
        ("engine-a".into(), dummy_engine("engine-a")),
        ("engine-b".into(), dummy_engine("engine-b")),
    ]);
    let holds = BTreeMap::new();
    let refusals = Refusals::default();
    let live = LiveMeters {
        meters: Some(tmp.path()),
        holds: &holds,
        refusals: &refusals,
        engines: &engines,
        has_unit: &|_| true,
        now: 10_000,
    };
    let r = routed("engine-a", &[(95.0, "engine-b")]);
    refusals.record("engine-a", 9_990);
    // No reading of the next engine: a refused look still moves onto it.
    assert_eq!(
        on(&r, &live, &["engine-a".into()]).as_deref(),
        Some("engine-b")
    );
    // Both tried: nothing left.
    assert_eq!(
        on(&r, &live, &["engine-a".into(), "engine-b".into()]),
        None
    );
    // An engine the reviewer has no look unit for is never moved onto.
    let no_unit = LiveMeters {
        has_unit: &|e| e != "engine-b",
        ..live
    };
    assert_eq!(on(&r, &no_unit, &["engine-a".into()]), None);
    // Starting, the first engine runs, held or not: its look fails there.
    assert_eq!(on(&r, &no_unit, &[]).as_deref(), Some("engine-a"));
}

#[test]
fn live_meters_honor_fresh_stale_holds_legacy_and_local_refusal_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let meters_dir = tmp.path().join("meters");
    let holds_dir = tmp.path().join("holds");
    fs::create_dir_all(&holds_dir).unwrap();

    let engines = BTreeMap::from([
        ("antigravity".into(), dummy_engine("antigravity")),
        ("claude".into(), dummy_engine("claude")),
    ]);
    let now = 10_000_i64;
    write_meter(&meters_dir, "antigravity", 96.0, false, 9900.0, 9910.0);
    write_meter(&meters_dir, "claude", 10.0, false, 9900.0, 9910.0);

    let refusals = Refusals::default();
    let r = routed("antigravity", &[(95.0, "claude")]);

    let holds = read_holds(Some(&holds_dir));
    let live = LiveMeters {
        meters: Some(&meters_dir),
        holds: &holds,
        refusals: &refusals,
        engines: &engines,
        has_unit: &|_| true,
        now,
    };
    assert_eq!(on(&r, &live, &[]).unwrap(), "claude");

    // Stale fallback meter (> FRESH) proves no room -> stays on primary if primary < 100.
    write_meter(
        &meters_dir,
        "claude",
        10.0,
        false,
        1000.0,
        (now as f64) - FRESH,
    );
    let live_stale = LiveMeters {
        meters: Some(&meters_dir),
        holds: &holds,
        refusals: &refusals,
        engines: &engines,
        has_unit: &|_| true,
        now,
    };
    assert_eq!(on(&r, &live_stale, &[]).unwrap(), "antigravity");

    // Refresh claude meter, then add non-owner hold older than requested_at -> meter recovers it.
    write_meter(&meters_dir, "antigravity", 10.0, false, 9900.0, 9910.0);
    write_meter(&meters_dir, "claude", 10.0, false, 9900.0, 9910.0);
    fs::write(
        holds_dir.join(HOLDS_FILE),
        r#"{"version":2,"holds":{"antigravity":{"owner":false,"until":20000,"said":"quota","job":"j1","at":9800,"unknown_extra":1}}}"#,
    )
    .unwrap();
    let recovered_holds = read_holds(Some(&holds_dir));
    let live_rec = LiveMeters {
        meters: Some(&meters_dir),
        holds: &recovered_holds,
        refusals: &refusals,
        engines: &engines,
        has_unit: &|_| true,
        now,
    };
    assert!(!live_rec.short("antigravity", 100.0));

    // Owner pause (`owner: true`) stays held even with fresh meter room.
    fs::write(
        holds_dir.join(HOLDS_FILE),
        r#"{"version":2,"holds":{"antigravity":{"owner":true,"until":20000,"said":"paused","job":"j1","at":9800}}}"#,
    )
    .unwrap();
    let owner_holds = read_holds(Some(&holds_dir));
    let live_owner = LiveMeters {
        meters: Some(&meters_dir),
        holds: &owner_holds,
        refusals: &refusals,
        engines: &engines,
        has_unit: &|_| true,
        now,
    };
    assert!(live_owner.short("antigravity", 100.0));
    assert_eq!(on(&r, &live_owner, &[]).unwrap(), "claude");

    // Global owner mirror in legacy `.usage.json` holds every engine.
    fs::remove_file(holds_dir.join(HOLDS_FILE)).unwrap();
    fs::write(
        holds_dir.join(LEGACY_HOLDS_FILE),
        r#"{"until":20000,"said":"owner","job":".usage-owner-abcd1234","at":9800}"#,
    )
    .unwrap();
    let legacy_global = read_holds(Some(&holds_dir));
    let live_global = LiveMeters {
        meters: Some(&meters_dir),
        holds: &legacy_global,
        refusals: &refusals,
        engines: &engines,
        has_unit: &|_| true,
        now,
    };
    assert!(live_global.short("claude", 100.0));
    assert!(live_global.short("antigravity", 100.0));

    // Local refusal hold stays active until cleared, UNSAID_SECS expires, or fresher meter arrives.
    refusals.record("antigravity", 9950);
    assert!(refusals.active("antigravity", Some(&meters_dir), 9960));
    assert!(!refusals.active("antigravity", Some(&meters_dir), 9950 + UNSAID_SECS));
    write_meter(&meters_dir, "antigravity", 20.0, false, 9960.0, 9965.0);
    assert!(!refusals.active("antigravity", Some(&meters_dir), 9970));
    refusals.record("claude", 9950);
    assert!(refusals.active("claude", Some(&meters_dir), 9960));
    refusals.clear("claude");
    assert!(!refusals.active("claude", Some(&meters_dir), 9960));
}

#[test]
fn a_look_allows_model_null_and_rejects_effort_without_model() {
    let engines = BTreeMap::from([("claude".into(), dummy_engine("claude"))]);
    let units = BTreeMap::from([("claude".into(), ())]);

    let make_in_force = |model: Option<&str>, effort: Option<&str>| InForce {
        roles: BTreeMap::from([(
            "*".into(),
            Route {
                engine: "claude".into(),
                over: vec![],
            },
        )]),
        models: BTreeMap::from([(
            "review claude".into(),
            burrow_settings::roles::Tuning {
                model: model.map(str::to_owned),
                effort: effort.map(str::to_owned),
            },
        )]),
        offers: BTreeMap::from([(
            "claude".into(),
            Offer {
                models: vec![],
                efforts: vec!["high".into()],
            },
        )]),
        plugin_models: BTreeMap::new(),
        removed_fallbacks: BTreeMap::new(),
    };

    // (None, None) -> allowed with empty offers.
    let look = |in_force: &InForce| {
        pick(
            in_force,
            "review",
            "acme/widget",
            &[],
            &burrow_settings::resolve::Unmetered,
            &engines,
            &units,
        )
        .map(Option::unwrap)
    };
    let resolved = look(&make_in_force(None, None)).unwrap();
    assert_eq!(resolved.model, None);
    assert_eq!(resolved.effort, None);

    // (None, Some("high")) without unambiguous single plugin model -> rejected.
    let err = look(&make_in_force(None, Some("high"))).unwrap_err();
    assert!(err.contains("requires a model"), "{err}");

    // No surface or no look unit for the engine the route names: refused,
    // never run elsewhere.
    let err = pick(
        &make_in_force(None, None),
        "review",
        "acme/widget",
        &[],
        &burrow_settings::resolve::Unmetered,
        &BTreeMap::new(),
        &units,
    )
    .unwrap_err();
    assert!(err.contains("no configured engine surface"), "{err}");
    let err = pick(
        &make_in_force(None, None),
        "review",
        "acme/widget",
        &[],
        &burrow_settings::resolve::Unmetered,
        &engines,
        &BTreeMap::<String, ()>::new(),
    )
    .unwrap_err();
    assert!(err.contains("no look unit manager"), "{err}");
}
