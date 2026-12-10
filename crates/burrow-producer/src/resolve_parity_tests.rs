//! The flow's choice for a role ([`crate::jobs::choice`]) and its check of a
//! repo's job ([`crate::jobs::runnable`]) held to the one resolver's parity
//! table. They read flat offers here, where they agree with the resolver;
//! an installed plugin's own catalog, model by model, is burrow#2027's.
use crate::jobs;
use burrow_settings::resolve::parity::{self, CASES};
use burrow_settings::resolve::{ResolveInput, Unmetered, resolve};

#[test]
fn the_flows_choice_and_a_repos_check_agree_with_the_one_resolver() {
    let mut ran = 0;
    for case in CASES.iter().filter(|c| c.plain()) {
        let dir = tempfile::tempdir().unwrap();
        let settings = parity::config(dir.path(), case.lines);
        let in_force = settings.roles().unwrap();
        // The flow's choice is the machine's: the role's, with no repo's.
        let machine = resolve(
            &in_force,
            &ResolveInput {
                role: case.role,
                ..Default::default()
            },
            &Unmetered,
        )
        .unwrap();
        let choice =
            jobs::choice(&settings, case.role).unwrap_or_else(|e| panic!("{}: {e}", case.name));
        assert_eq!(
            (choice.engine.as_str(), &choice.model, &choice.effort),
            (machine.engine.as_str(), &machine.model, &machine.effort),
            "{}",
            case.name
        );
        let Some(repo) = case.repo else {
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
            ran += 1;
            continue;
        };
        // In a repo, a job runs as the flow chose exactly when the
        // resolver gives that repo the machine's own.
        let offer = jobs::offered(&settings, case.role).unwrap();
        let same = (case.engine, case.model, case.effort)
            == (
                machine.engine.as_str(),
                machine.model.as_deref(),
                machine.effort.as_deref(),
            );
        let held = jobs::runnable(&settings, case.role, repo, &offer, Some(&choice));
        assert_eq!(held.is_ok(), same, "{}: {held:?}", case.name);
        // Unchosen, it runs wherever the repo's route is the plugin's engine.
        let unchosen = jobs::runnable(&settings, case.role, repo, &offer, None);
        assert_eq!(
            unchosen.is_ok(),
            case.engine == offer.engine,
            "{}: {unchosen:?}",
            case.name
        );
        ran += 1;
    }
    assert!(ran >= 7, "{ran}");
}
