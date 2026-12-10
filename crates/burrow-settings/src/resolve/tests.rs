//! The resolver against the shared parity table, then the picker's order,
//! pins and removed plugins, a reviewer's look moving on after a refusal,
//! and settling a model and effort against either catalog.
use super::parity::CASES;
use super::*;
use crate::plugins::PluginModel;
use crate::roles::{Offer, Tuning};
use conary_core::plugin::{Capabilities, Model, Sandbox};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn every_parity_case_resolves_as_it_says() {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let in_force = super::parity::config(dir.path(), case.lines)
            .roles()
            .unwrap();
        let got = resolve(
            &in_force,
            &ResolveInput {
                role: case.role,
                repo: case.repo,
                pin: case.pin,
                refused: &[],
            },
            &case.holds,
        )
        .unwrap_or_else(|e| panic!("{}: {e}", case.name));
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
        assert!(!got.fell_back, "{}", case.name);
    }
}

/// Stand-in meters: each engine's use in percent (None: no fit reading),
/// whether a hold has it out of usage, and the engines the caller can't run.
#[derive(Default)]
struct Stand {
    engines: BTreeMap<&'static str, (Option<f64>, bool)>,
    away: BTreeSet<&'static str>,
}

impl Stand {
    fn with(mut self, engine: &'static str, used: Option<f64>, out: bool) -> Self {
        self.engines.insert(engine, (used, out));
        self
    }

    fn away(mut self, engine: &'static str) -> Self {
        self.away.insert(engine);
        self
    }
}

impl HoldState for Stand {
    fn short(&self, e: &str, pct: f64) -> bool {
        let (used, out) = self.engines.get(e).copied().unwrap_or_default();
        out || used.is_some_and(|u| u >= pct)
    }

    fn room(&self, e: &str) -> bool {
        let (used, out) = self.engines.get(e).copied().unwrap_or_default();
        !out && used.is_some_and(|u| u < 100.0)
    }

    fn runs_here(&self, e: &str) -> bool {
        !self.away.contains(e)
    }
}

/// Settings where every role takes ROUTE, every engine offers one model at
/// one effort, and each engine's tuning names it.
fn routed(route: &str) -> InForce {
    let engines = ["engine-a", "engine-b", "engine-c", "engine-d"];
    let words: Vec<&str> = route.split_whitespace().collect();
    InForce {
        roles: BTreeMap::from([("*".to_owned(), crate::roles::route(&words).unwrap())]),
        models: engines
            .iter()
            .map(|e| {
                (
                    format!("* {e}"),
                    Tuning {
                        model: Some(format!("{e}-model")),
                        effort: Some("low".into()),
                    },
                )
            })
            .collect(),
        offers: engines
            .iter()
            .map(|e| {
                (
                    (*e).to_owned(),
                    Offer {
                        models: vec![format!("{e}-model")],
                        efforts: vec!["low".into()],
                    },
                )
            })
            .collect(),
        plugin_models: BTreeMap::new(),
        removed_fallbacks: BTreeMap::new(),
    }
}

fn on(in_force: &InForce, input: ResolveInput<'_>, holds: &impl HoldState) -> (String, bool) {
    let got = resolve(in_force, &input, holds).unwrap();
    assert_eq!(got.model, Some(format!("{}-model", got.engine)));
    (got.engine, got.waits)
}

fn start(route: &str, holds: &Stand) -> (String, bool) {
    on(&routed(route), ResolveInput::default(), holds)
}

const CHAIN: &str = "engine-a over 95 engine-b over 100 engine-c";

fn three(m: &Stand) -> String {
    start(CHAIN, m).0
}

#[test]
fn each_engine_along_the_route_is_taken_in_order() {
    // The first with room under its threshold.
    let m = Stand::default()
        .with("engine-a", Some(50.0), false)
        .with("engine-b", Some(0.0), false)
        .with("engine-c", Some(0.0), false);
    assert_eq!(three(&m), "engine-a");
    // Past it: the second.
    let m = m.with("engine-a", Some(96.0), false);
    assert_eq!(three(&m), "engine-b");
    // The second used up: the third, which has room.
    let m = m.with("engine-b", Some(100.0), false);
    assert_eq!(three(&m), "engine-c");
    // The third without room: back to the first, whose work waits for it.
    let m = m.with("engine-c", Some(100.0), false);
    assert_eq!(three(&m), "engine-a");
    // The third's meter unreadable: never moved onto.
    let m = m.with("engine-c", None, false);
    assert_eq!(three(&m), "engine-a");
}

#[test]
fn the_first_engine_takes_its_place_back_as_soon_as_it_has_room() {
    let out =
        Stand::default()
            .with("engine-a", Some(10.0), true)
            .with("engine-b", Some(0.0), false);
    assert_eq!(three(&out), "engine-b");
    // The hold gone and a fresh reading under the threshold: nothing
    // remembered the move.
    let back = out.with("engine-a", Some(10.0), false);
    assert_eq!(three(&back), "engine-a");
}

#[test]
fn a_stale_reading_moves_nothing_but_a_refusal_does() {
    // No fit reading of the first: it runs as it stands.
    let stale = Stand::default()
        .with("engine-a", None, false)
        .with("engine-b", Some(0.0), false);
    assert_eq!(three(&stale), "engine-a");
    // Out of usage by its refusal's hold, whatever its reading.
    let refused = stale.with("engine-a", None, true);
    assert_eq!(three(&refused), "engine-b");
}

#[test]
fn past_every_threshold_the_first_that_can_run_takes_it() {
    // The first past its threshold but not out, the second past its own,
    // the third without room: the first.
    let at_30 = "engine-a over 95 engine-b over 30 engine-c";
    let m = Stand::default()
        .with("engine-a", Some(97.0), false)
        .with("engine-b", Some(40.0), false)
        .with("engine-c", Some(100.0), false);
    assert_eq!(start(at_30, &m), ("engine-a".into(), false));
    // The first out: the second, past its threshold, still runs.
    let m = m.with("engine-a", Some(97.0), true);
    assert_eq!(start(at_30, &m), ("engine-b".into(), false));
    // The third with room: past the second's threshold, the third.
    let m = m.with("engine-c", Some(5.0), false);
    assert_eq!(start(at_30, &m), ("engine-c".into(), false));
}

#[test]
fn a_single_hop_route_moves_as_it_always_did_and_waits_when_nothing_can_run() {
    let hop = "engine-a over 80 engine-b";
    let m = Stand::default().with("engine-b", Some(0.0), false);
    // No reading of the first: no move.
    assert_eq!(start(hop, &m), ("engine-a".into(), false));
    for (used, expected) in [(79.0, "engine-a"), (80.0, "engine-b"), (100.0, "engine-b")] {
        let m =
            Stand::default()
                .with("engine-a", Some(used), false)
                .with("engine-b", Some(0.0), false);
        assert_eq!(start(hop, &m), (expected.into(), false), "{used}");
    }
    // Nowhere to go: the first engine, whose work waits.
    let m = Stand::default().with("engine-a", Some(100.0), false);
    assert_eq!(start(hop, &m), ("engine-a".into(), true));
    // A route of one engine is that engine, waiting while it's out.
    assert_eq!(start("engine-a", &m), ("engine-a".into(), true));
    assert_eq!(
        start("engine-a", &Stand::default()),
        ("engine-a".into(), false)
    );
}

/// The reviewer's surfaces: an engine it can't run is never moved onto, but
/// the route's first starts as it stands, surface or not, and its look
/// fails there rather than running somewhere else.
#[test]
fn an_engine_the_caller_cant_run_is_never_moved_onto() {
    let r = "engine-a over 95 engine-b over 90 engine-c";
    let m = Stand::default()
        .with("engine-a", Some(10.0), false)
        .with("engine-b", Some(0.0), false);
    assert_eq!(start(r, &m).0, "engine-a");
    // Short at 95, the second with room takes it.
    let m = m.with("engine-a", Some(96.0), false);
    assert_eq!(start(r, &m).0, "engine-b");
    // Not where the caller can run it: the third, which has room.
    let m = m.away("engine-b").with("engine-c", Some(0.0), false);
    assert_eq!(start(r, &m).0, "engine-c");
    // The first out of usage and nothing it may move onto: the first.
    let m = m.with("engine-a", None, true).with("engine-c", None, false);
    assert_eq!(start(r, &m), ("engine-a".into(), true));
    // The first itself away: it still starts.
    assert_eq!(start(r, &Stand::default().away("engine-a")).0, "engine-a");
}

#[test]
fn a_pin_starts_the_route_where_it_names_the_engine() {
    let in_force = routed(CHAIN);
    let pinned = |pin, m: &Stand| {
        on(
            &in_force,
            ResolveInput {
                pin: Some(pin),
                ..Default::default()
            },
            m,
        )
    };
    // Named on the route: the chain from it on.
    assert_eq!(pinned("engine-b", &Stand::default()).0, "engine-b");
    let m =
        Stand::default()
            .with("engine-b", Some(100.0), false)
            .with("engine-c", Some(0.0), false);
    assert_eq!(pinned("engine-b", &m).0, "engine-c");
    // Never back before it, even with the first's room.
    let m = m
        .with("engine-a", Some(0.0), false)
        .with("engine-c", Some(100.0), false);
    assert_eq!(pinned("engine-b", &m), ("engine-b".into(), true));
    // Not on the route: it runs alone, out of usage or not.
    let m = Stand::default()
        .with("engine-d", Some(100.0), true)
        .with("engine-a", Some(0.0), false);
    assert_eq!(pinned("engine-d", &m), ("engine-d".into(), false));
}

#[test]
fn a_pin_on_a_removed_plugin_takes_its_recorded_fallback() {
    let mut in_force = routed("engine-a");
    in_force
        .removed_fallbacks
        .insert("gone".into(), "engine-c".into());
    let got = resolve(
        &in_force,
        &ResolveInput {
            pin: Some("gone"),
            ..Default::default()
        },
        &Unmetered,
    )
    .unwrap();
    assert_eq!(
        (got.engine.as_str(), got.model.as_deref(), got.fell_back),
        ("engine-c", Some("engine-c-model"), true)
    );
    // A pin whose plugin is offered again runs as pinned.
    in_force
        .removed_fallbacks
        .insert("engine-b".into(), "engine-c".into());
    let got = resolve(
        &in_force,
        &ResolveInput {
            pin: Some("engine-b"),
            ..Default::default()
        },
        &Unmetered,
    )
    .unwrap();
    assert_eq!((got.engine.as_str(), got.fell_back), ("engine-b", false));
}

#[test]
fn a_retired_or_malformed_pin_is_refused() {
    let in_force = routed("engine-a");
    for pin in ["codex", "Engine A", ""] {
        let err = resolve(
            &in_force,
            &ResolveInput {
                pin: Some(pin),
                ..Default::default()
            },
            &Unmetered,
        )
        .unwrap_err();
        assert_eq!(err, format!("unknown engine {pin}"));
    }
}

/// The resolver refuses a route by the route's own check, the one the
/// door and read path apply: a retired or malformed engine anywhere on it,
/// an engine named twice, or a percent out of range (burrow#2035).
#[test]
fn a_route_its_own_check_refuses_is_refused() {
    let hop = |pct: f64, engine: &str| crate::roles::Hop {
        pct,
        engine: engine.into(),
    };
    let routes = [
        Route {
            engine: "codex".into(),
            over: vec![],
        },
        Route {
            engine: "engine-a".into(),
            over: vec![hop(90.0, "Engine B")],
        },
        Route {
            engine: "engine-a".into(),
            over: vec![hop(90.0, "engine-b"), hop(80.0, "engine-a")],
        },
        Route {
            engine: "engine-a".into(),
            over: vec![hop(120.0, "engine-b")],
        },
    ];
    for route in routes {
        let mut in_force = routed("engine-a");
        in_force.roles.insert("*".into(), route.clone());
        let want = route.check().unwrap_err();
        let err = resolve(&in_force, &ResolveInput::default(), &Unmetered).unwrap_err();
        assert_eq!(err, want, "{}", route.text());
    }
}

/// A pin is held to the same engine-name rule as the route's engines.
#[test]
fn a_pin_is_held_to_the_route_engine_rule() {
    let in_force = routed("engine-a");
    for name in ["codex", "Engine A", "", "engine-z", "-a"] {
        let got = resolve(
            &in_force,
            &ResolveInput {
                pin: Some(name),
                ..Default::default()
            },
            &Unmetered,
        );
        assert_eq!(
            got.err(),
            crate::roles::engine_syntax(name).err(),
            "{name:?}"
        );
    }
}

/// A reviewer's look moving on after a usage refusal: the engines it
/// already tried are never taken again, and an engine with no reading may
/// be (burrow#2025 holds this against `docs/settings.md`).
#[test]
fn pick_fallback_skips_tried_and_allows_unmetered_configured_hop() {
    let in_force = routed("engine-a over 95 engine-b over 90 engine-c");
    let after = |refused: &[String], m: &Stand| {
        on(
            &in_force,
            ResolveInput {
                refused,
                ..Default::default()
            },
            m,
        )
    };
    let m = Stand::default()
        .with("engine-a", None, true)
        .away("engine-c");
    // The first refused, the second with no reading: the second.
    assert_eq!(after(&["engine-a".into()], &m), ("engine-b".into(), false));
    // Both tried: nothing left that may take it.
    assert_eq!(
        after(&["engine-a".into(), "engine-b".into()], &m),
        ("engine-a".into(), true)
    );
    // The second out of usage, the third runnable with room: the third.
    let mut m = m
        .with("engine-b", None, true)
        .with("engine-c", Some(0.0), false);
    m.away.clear();
    assert_eq!(after(&["engine-a".into()], &m), ("engine-c".into(), false));
    // Room under its threshold beats room alone, which beats no reading.
    let m =
        Stand::default()
            .with("engine-b", Some(95.0), false)
            .with("engine-c", Some(10.0), false);
    assert_eq!(after(&["engine-a".into()], &m).0, "engine-c");
    let m = m.with("engine-c", None, false);
    assert_eq!(after(&["engine-a".into()], &m).0, "engine-b");
    // The first, not refused, may be taken again.
    let m = Stand::default().with("engine-a", Some(10.0), false);
    assert_eq!(after(&["engine-b".into()], &m).0, "engine-a");
}

fn offers(models: &[(&str, &[&str])]) -> Offers {
    Offers {
        models: models
            .iter()
            .map(|(id, efforts)| Model {
                id: (*id).into(),
                efforts: efforts.iter().map(|e| (*e).into()).collect(),
                context_tokens: None,
                max_output_tokens: None,
            })
            .collect(),
        capabilities: Capabilities {
            sandbox: Sandbox::None,
            network: false,
            devices: vec![],
            mcp: false,
        },
        meters: vec![],
    }
}

fn settled(
    model: Option<&str>,
    effort: Option<&str>,
    catalog: &impl Catalog,
) -> Result<(Option<String>, Option<String>), String> {
    settle("engine-a", model, effort, catalog)
}

fn pair(model: &str, effort: Option<&str>) -> (Option<String>, Option<String>) {
    (Some(model.into()), effort.map(Into::into))
}

#[test]
fn settling_against_a_plugins_offers_is_offers_allows() {
    let two = offers(&[("m1", &["low"]), ("m2", &["high"])]);
    assert_eq!(settled(None, None, &two), Ok((None, None)));
    assert_eq!(settled(Some("m1"), None, &two), Ok(pair("m1", None)));
    assert_eq!(
        settled(Some("m2"), Some("high"), &two),
        Ok(pair("m2", Some("high")))
    );
    // Another model's effort, or a model it doesn't offer.
    let err = settled(Some("m1"), Some("high"), &two).unwrap_err();
    assert!(err.contains("does not offer model \"m1\""), "{err}");
    assert!(err.contains("\"high\""), "{err}");
    assert!(settled(Some("m3"), None, &two).is_err());
    // Every named model and effort settles exactly when `allows` says so.
    for model in ["m1", "m2", "m3"] {
        for effort in [None, Some("low"), Some("high"), Some("max")] {
            assert_eq!(
                settled(Some(model), effort, &two).is_ok(),
                two.allows(Some(model), effort),
                "{model} {effort:?}"
            );
        }
    }
    // An effort alone: the only model, or refused.
    let err = settled(None, Some("low"), &two).unwrap_err();
    assert!(err.contains("requires a model"), "{err}");
    let one = offers(&[("only", &["high"])]);
    assert_eq!(
        settled(None, Some("high"), &one),
        Ok(pair("only", Some("high")))
    );
    assert!(settled(None, Some("low"), &one).is_err());
    let err = settled(None, Some("low"), &offers(&[])).unwrap_err();
    assert!(err.contains("requires a model"), "{err}");
}

#[test]
fn settling_against_the_settings_takes_a_plugins_catalog_model_by_model() {
    let mut in_force = routed("engine-a");
    in_force.offers.insert(
        "engine-a".into(),
        Offer {
            models: vec!["m1".into(), "m2".into()],
            efforts: vec!["low".into(), "high".into()],
        },
    );
    // The flat offer: every model at every effort.
    assert_eq!(
        settled(Some("m1"), Some("high"), &in_force),
        Ok(pair("m1", Some("high")))
    );
    assert!(settled(Some("m3"), None, &in_force).is_err());
    assert!(settled(Some("m1"), Some("max"), &in_force).is_err());
    // An effort alone needs an installed plugin's only model.
    let err = settled(None, Some("low"), &in_force).unwrap_err();
    assert!(err.contains("requires a model"), "{err}");
    // An installed plugin's own catalog, model by model.
    let plugin = |models: &[(&str, &[&str])]| {
        models
            .iter()
            .map(|(id, efforts)| PluginModel {
                id: (*id).into(),
                efforts: efforts.iter().map(|e| (*e).into()).collect(),
                context_tokens: None,
                max_output_tokens: None,
            })
            .collect::<Vec<_>>()
    };
    in_force.plugin_models.insert(
        "engine-a".into(),
        plugin(&[("m1", &["low"]), ("m2", &["high"])]),
    );
    assert_eq!(
        settled(Some("m1"), Some("low"), &in_force),
        Ok(pair("m1", Some("low")))
    );
    let err = settled(Some("m1"), Some("high"), &in_force).unwrap_err();
    assert!(err.contains("m1") && err.contains("high"), "{err}");
    let err = settled(None, Some("high"), &in_force).unwrap_err();
    assert!(err.contains("requires a model"), "{err}");
    in_force
        .plugin_models
        .insert("engine-a".into(), plugin(&[("only", &["high"])]));
    assert_eq!(
        settled(None, Some("high"), &in_force),
        Ok(pair("only", Some("high")))
    );
    assert_eq!(settled(None, None, &in_force), Ok((None, None)));
}
