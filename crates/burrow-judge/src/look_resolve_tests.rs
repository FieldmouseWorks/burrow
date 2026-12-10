//! A look's engine, model and effort held to the one resolver's parity
//! table, and to an engine's offer model by model.
use super::*;
use burrow_settings::plugins::PluginModel;
use burrow_settings::resolve::parity::{self, CASES, ENGINES};
use conary_core::plugin::{
    Capabilities, Choice as Chosen, Context, Execution, Identity, Model, Negotiated, Offers,
    Sandbox,
};
use std::path::PathBuf;

fn surfaces() -> BTreeMap<String, EngineConfig> {
    ENGINES
        .iter()
        .map(|e| {
            (
                (*e).to_owned(),
                EngineConfig {
                    plugin: PathBuf::from(format!("/bin/{e}")),
                    unit: format!("autoland-judge-look-{e}"),
                    credential: format!("judge-login-{e}"),
                    credential_env: "CRED".into(),
                    hosts: vec!["api.example.com".into()],
                },
            )
        })
        .collect()
}

/// A request the flow made, choosing CHOSEN, negotiated with OFFERS.
fn request(chosen: Option<(&str, &str, Option<&str>)>, offers: Option<Offers>) -> Request {
    let mut request = Request::describe();
    request.execution = Some(Execution {
        choice: chosen.map(|(engine, model, effort)| Chosen {
            engine: engine.into(),
            model: Some(model.into()),
            effort: effort.map(Into::into),
        }),
        context: Context::Fresh,
    });
    request.negotiated = offers.map(|offers| Negotiated {
        by: Identity {
            engine: chosen.map_or("engine-a", |c| c.0).into(),
            session: None,
        },
        offers,
    });
    request
}

#[test]
fn a_look_resolves_every_parity_case_as_the_one_resolver_does() {
    let mut ran = 0;
    for case in CASES.iter().filter(|c| c.plain()) {
        // A look always names a model: the flow's, or the role's.
        let Some(model) = case.model else { continue };
        let dir = tempfile::tempdir().unwrap();
        let in_force = parity::config(dir.path(), case.lines).roles().unwrap();
        let repo = case.repo.unwrap_or("other/repo");
        let expected = (case.engine, model, case.effort);
        for request in [request(None, None), request(Some(expected), None)] {
            let (engine, model, effort, surface) =
                resolve(&in_force, case.role, repo, &request, &surfaces())
                    .unwrap_or_else(|e| panic!("{}: {e}", case.name));
            assert_eq!(
                (engine.as_str(), model.as_str(), effort.as_deref()),
                expected,
                "{}",
                case.name
            );
            assert_eq!(surface.unit, format!("autoland-judge-look-{engine}"));
        }
        ran += 1;
    }
    assert!(ran >= 6, "{ran}");
}

/// An installed plugin whose models each take their own efforts: a look
/// asks for a model at an effort that model takes, never one another model
/// of the same engine takes.
#[test]
fn a_look_holds_its_choice_to_the_engines_offer_model_by_model() {
    let dir = tempfile::tempdir().unwrap();
    let mut in_force = parity::config(dir.path(), &[]).roles().unwrap();
    in_force.plugin_models.insert(
        "engine-a".into(),
        vec![
            PluginModel {
                id: "model-a1".into(),
                efforts: vec!["low".into()],
                context_tokens: None,
                max_output_tokens: None,
            },
            PluginModel {
                id: "model-a2".into(),
                efforts: vec!["high".into()],
                context_tokens: None,
                max_output_tokens: None,
            },
        ],
    );
    let surfaces = surfaces();
    let look = |chosen| {
        resolve(
            &in_force,
            "judge",
            "sam/box",
            &request(chosen, None),
            &surfaces,
        )
    };
    assert!(look(Some(("engine-a", "model-a1", Some("low")))).is_ok());
    assert!(look(Some(("engine-a", "model-a2", Some("high")))).is_ok());
    let err = look(Some(("engine-a", "model-a1", Some("high")))).unwrap_err();
    assert!(err.contains("model-a1") && err.contains("high"), "{err}");
}

#[test]
fn a_look_holds_its_choice_to_what_the_flow_negotiated() {
    let dir = tempfile::tempdir().unwrap();
    let in_force = parity::config(dir.path(), &[]).roles().unwrap();
    let negotiated = |efforts: &[&str]| Offers {
        models: vec![Model {
            id: "model-a1".into(),
            efforts: efforts.iter().map(|e| (*e).into()).collect(),
            context_tokens: None,
            max_output_tokens: None,
        }],
        capabilities: Capabilities {
            sandbox: Sandbox::Brings,
            network: false,
            devices: vec![],
            mcp: false,
        },
        meters: vec![],
    };
    let chosen = Some(("engine-a", "model-a1", Some("low")));
    let look = |offers| {
        resolve(
            &in_force,
            "judge",
            "sam/box",
            &request(chosen, Some(offers)),
            &surfaces(),
        )
    };
    assert!(look(negotiated(&["low"])).is_ok());
    let err = look(negotiated(&["high"])).unwrap_err();
    assert!(err.contains("model-a1") && err.contains("low"), "{err}");
    // Another engine than the route's, a model the role can't name, or no
    // surface for the engine: refused before any of it runs.
    let err = resolve(
        &in_force,
        "judge",
        "sam/box",
        &request(Some(("engine-b", "model-b1", None)), None),
        &surfaces(),
    )
    .unwrap_err();
    assert!(err.contains("the flow chose engine engine-b"), "{err}");
    let err = resolve(
        &in_force,
        "judge",
        "sam/box",
        &request(None, None),
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert!(err.contains("no configured judge engine surface"), "{err}");
}
