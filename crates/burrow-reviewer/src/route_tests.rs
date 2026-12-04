use super::*;
use burrow_settings::roles::{Hop, Offer};
use burrow_usage_reset::meter::{FRESH, Window};
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Default)]
struct StubMeters {
    short_100: BTreeSet<String>,
    short_threshold: BTreeSet<String>,
    room: BTreeSet<String>,
    configured: BTreeSet<String>,
}

impl Meters for StubMeters {
    fn short(&self, engine: &str, pct: f64) -> bool {
        if pct >= 100.0 {
            self.short_100.contains(engine)
        } else {
            self.short_100.contains(engine) || self.short_threshold.contains(engine)
        }
    }

    fn room(&self, engine: &str) -> bool {
        self.room.contains(engine)
    }

    fn configured(&self, engine: &str) -> bool {
        self.configured.contains(engine)
    }
}

fn route(first: &str, hops: &[(f64, &str)]) -> Route {
    Route {
        engine: first.to_owned(),
        over: hops
            .iter()
            .map(|(pct, engine)| Hop {
                pct: *pct,
                engine: (*engine).to_owned(),
            })
            .collect(),
    }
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

#[test]
fn pick_initial_matches_proactive_route_precedence() {
    let r = route("antigravity", &[(95.0, "claude"), (90.0, "custom")]);

    // Primary not short -> stays on primary even when fallback has room.
    let mut m = StubMeters::default();
    m.configured.extend(["antigravity".into(), "claude".into()]);
    m.room.insert("claude".into());
    assert_eq!(pick_initial(&r, &m), "antigravity");

    // Primary short at 95%, claude configured and has room -> moves to claude.
    m.short_threshold.insert("antigravity".into());
    assert_eq!(pick_initial(&r, &m), "claude");

    // Fallback with no room is never chosen proactively when primary is <100%.
    m.room.remove("claude");
    assert_eq!(pick_initial(&r, &m), "antigravity");

    // Unconfigured fallback with room is skipped in favor of next configured hop with room.
    m.room.insert("claude".into());
    m.configured.remove("claude");
    m.configured.insert("custom".into());
    m.room.insert("custom".into());
    assert_eq!(pick_initial(&r, &m), "custom");

    // Primary 100%-full, fallback room + short at threshold -> pass 2 picks fallback.
    let mut m2 = StubMeters::default();
    m2.configured
        .extend(["antigravity".into(), "claude".into()]);
    m2.short_100.insert("antigravity".into());
    m2.room.insert("claude".into());
    m2.short_threshold.insert("claude".into());
    assert_eq!(pick_initial(&r, &m2), "claude");
}

#[test]
fn pick_fallback_skips_tried_and_allows_unmetered_configured_hop() {
    let r = route("antigravity", &[(95.0, "claude"), (90.0, "custom")]);
    let mut m = StubMeters::default();
    m.configured.extend(["antigravity".into(), "claude".into()]);
    m.short_100.insert("antigravity".into());

    // After antigravity refuses for usage and claude is unmetered (room=false,
    // short_100=false), pass 3 still picks configured claude as fallback.
    assert_eq!(
        pick_fallback(&r, &m, &["antigravity".into()]),
        Some("claude")
    );

    // Once claude is also tried or exhausted, returns None.
    assert_eq!(
        pick_fallback(&r, &m, &["antigravity".into(), "claude".into()]),
        None
    );

    // If claude is held/100%-full and custom is configured with room -> picks custom.
    m.short_100.insert("claude".into());
    m.configured.insert("custom".into());
    m.room.insert("custom".into());
    assert_eq!(
        pick_fallback(&r, &m, &["antigravity".into()]),
        Some("custom")
    );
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
    let r = route("antigravity", &[(95.0, "claude")]);

    let holds = read_holds(Some(&holds_dir));
    let live = LiveMeters {
        meters: Some(&meters_dir),
        holds: &holds,
        refusals: &refusals,
        engines: &engines,
        has_unit: &|_| true,
        now,
    };
    assert_eq!(pick_initial(&r, &live), "claude");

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
    assert_eq!(pick_initial(&r, &live_stale), "antigravity");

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
    assert_eq!(pick_initial(&r, &live_owner), "claude");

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
fn resolve_for_engine_allows_model_null_and_rejects_effort_without_model() {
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
    let resolved = resolve_for_engine(
        &make_in_force(None, None),
        "review",
        "acme/widget",
        "claude",
        &engines,
        &units,
    )
    .unwrap();
    assert_eq!(resolved.model, None);
    assert_eq!(resolved.effort, None);

    // (None, Some("high")) without unambiguous single plugin model -> rejected.
    let err = resolve_for_engine(
        &make_in_force(None, Some("high")),
        "review",
        "acme/widget",
        "claude",
        &engines,
        &units,
    )
    .unwrap_err();
    assert!(err.contains("requires a model"), "{err}");
}
