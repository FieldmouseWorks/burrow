//! A turn's engine, model and effort held to the one resolver's parity
//! table through proj's own entry point, pins included.
use super::*;
use burrow_settings::resolve::parity::{self, CASES};

#[test]
fn a_turn_resolves_every_parity_case_as_the_one_resolver_does() {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let settings = parity::config(dir.path(), case.lines).roles().unwrap();
        let (choice, fell_back) =
            resolve_held(&settings, case.role, case.repo, case.pin, &case.holds)
                .unwrap_or_else(|e| panic!("{}: {e}", case.name));
        assert_eq!(
            (
                choice.engine.as_str(),
                choice.model.as_deref(),
                choice.effort.as_deref()
            ),
            (case.engine, case.model, case.effort),
            "{}",
            case.name
        );
        assert!(!fell_back, "{}", case.name);
    }
}

/// A pin naming a retired engine is refused in a job's own words, before
/// the settings are asked.
#[test]
fn a_retired_pin_is_refused_as_retired() {
    let dir = tempfile::tempdir().unwrap();
    let settings = parity::config(dir.path(), &[]).roles().unwrap();
    let err = resolve_held(
        &settings,
        "work",
        None,
        Some("codex"),
        &burrow_settings::resolve::Unmetered,
    )
    .unwrap_err();
    assert!(err.contains("Codex, which is retired"), "{err}");
}
