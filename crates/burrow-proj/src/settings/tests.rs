use std::fs;

use burrow_settings::schema::{Change, SETTINGS};
use serde_json::{Value, json};

use super::*;

/// The flake's values as tracked.nix renders them on a machine that sets
/// nothing, but the steward's rounds: a derived default worked out, as its
/// module does, from the values before it.
fn tracked() -> serde_json::Map<String, Value> {
    let mut values = burrow_settings::schema::Values::new();
    SETTINGS
        .iter()
        .filter(|s| s.change == Change::Deploy)
        .map(|s| {
            let (value, entry) = match s.name {
                "autoland.rounds" => (json!(3), json!({"value": 3, "set": true, "default": 5})),
                // A module the machine doesn't have: its default holds.
                n if n.starts_with("autoland.reviewers.") => {
                    (s.default_value().unwrap(), Value::Null)
                }
                _ => {
                    let d = s.default_given(&values).unwrap_or_else(|| {
                        panic!("{}: no default from the values before it", s.name)
                    });
                    (d.clone(), json!({"value": d, "set": false, "default": d}))
                }
            };
            values.insert(s.name.to_owned(), value);
            (s.name.to_owned(), entry)
        })
        .collect()
}

/// Puts the flake's values where the config says, as /etc has them.
fn set(cfg: &mut Config, tracked: serde_json::Map<String, Value>) {
    let file = cfg.jobs.join("settings.json");
    fs::write(&file, Value::Object(tracked).to_string()).unwrap();
    cfg.tracked_settings = Some(file);
}

fn show(cfg: &Config) -> Value {
    serde_json::from_str(&command(cfg, &["show".into(), "--json".into()]).unwrap()).unwrap()
}

#[test]
#[expect(clippy::too_many_lines, reason = "legacy test")]
fn every_option_shown_comes_from_the_schema() {
    let (d, mut cfg) = crate::usage::tests::rig();
    let overlay = d.path().join("settings/overlay.json");
    cfg.settings.as_mut().unwrap().overlay = overlay.clone();
    let roles_file = cfg.settings.as_ref().unwrap().roles_file();
    set(&mut cfg, tracked());

    // Nothing live yet: every live option at its default, naming its file.
    let doc = show(&cfg);
    let options = doc["options"].as_object().unwrap();
    let shown: Vec<_> = options.keys().map(String::as_str).collect();
    let mut declared: Vec<_> = SETTINGS.iter().map(|s| s.name).collect();
    declared.sort_unstable();
    assert_eq!(shown, declared);
    assert_eq!(
        options["autoland.rounds"],
        json!({"value": 3, "origin": "flake"})
    );
    // Derived defaults, from the values they're worked out from.
    assert_eq!(
        options["proj.pipelineSlots"],
        json!({"value": 1, "origin": "default"})
    );
    assert_eq!(
        options["proj.maxJobsPerProject"],
        json!({"value": 2, "origin": "default"})
    );
    assert_eq!(
        options["updates.renovate.app"],
        json!({"value": null, "origin": "default"})
    );
    // A role with nothing set shows the declared default, never an
    // implicit one: every role on Claude, on its own model.
    let unset = json!({"engine": "claude"});
    assert_eq!(options["proj.roles"]["value"]["*"], unset);
    assert_eq!(options["proj.roles"]["origin"], "default");
    assert_eq!(options["proj.roles"]["file"], json!(roles_file));
    assert_eq!(
        options["proj.models"]["value"]["* claude"],
        json!({"model": null, "effort": null})
    );
    assert_eq!(
        options["proj.engineOffers"]["value"]["claude"]["models"],
        json!([])
    );
    assert_eq!(options["proj.usageHolds"]["value"], json!({}));
    assert_eq!(options["proj.apiCredit"]["value"], Value::Null);
    assert_eq!(options["proj.apiCredit"]["origin"], "default");
    assert_eq!(options["proj.enginePlugins"]["value"], json!({}));
    assert_eq!(options["proj.enginePlugins"]["origin"], "default");

    // Each live value, set through the door and read as its turns read it.
    crate::config::tests::set(
        &mut cfg,
        d.path(),
        &[
            "role triage claude",
            "engines save cheap",
            "role fix@Sam/Box claude",
            "offer claude models small",
            "model triage claude small low",
            "model fix claude - high",
            "engines save usual",
        ],
    );
    crate::usage::hold(&cfg, crate::now() + 3600, "save usage").unwrap();
    let renews = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .date()
        .checked_add(jiff::ToSpan::days(10))
        .unwrap()
        .to_string();
    let policy = cfg.settings.as_ref().unwrap();
    policy
        .command(
            &["credit", "214.37", &renews, "200", "5"].map(String::from),
            "test",
        )
        .unwrap();
    let doc = show(&cfg);
    let options = &doc["options"];
    let usual_roles = json!({
        "*": {"engine": "claude"},
        "triage": {"engine": "claude"},
        "fix@sam/box": {"engine": "claude"},
    });
    assert_eq!(
        options["proj.roles"],
        json!({"value": usual_roles, "origin": "live", "file": roles_file})
    );
    assert_eq!(
        options["proj.models"]["value"],
        json!({"* claude": {"model": null, "effort": null},
               "* claude-api": {"model": null, "effort": null},
               "triage claude": {"model": "small", "effort": "low"},
               "fix claude": {"model": null, "effort": "high"}})
    );
    assert_eq!(
        options["proj.engineOffers"]["value"]["claude"]["models"],
        json!(["small"])
    );
    assert_eq!(options["proj.engineSetups"]["value"]["active"], "usual");
    assert_eq!(
        options["proj.engineSetups"]["value"]["saved"]["cheap"],
        json!({"roles": {"triage": {"engine": "claude"}}, "models": {}})
    );
    let credit = &options["proj.apiCredit"];
    assert_eq!(credit["origin"], "live");
    assert_eq!(credit["file"], json!(policy.credit_file()));
    assert_eq!(credit["value"]["budgetUsd"], json!(214.37));
    assert_eq!(credit["value"]["renews"], json!(renews));
    let hold = &options["proj.usageHolds"];
    assert_eq!(hold["origin"], "live");
    assert_eq!(hold["value"]["*"]["owner"], true);
    assert_eq!(hold["value"]["*"]["reason"], "save usage");
    let text = command(&cfg, &[]).unwrap();
    assert_eq!(text.lines().count(), SETTINGS.len());
    assert!(
        text.lines()
            .any(|l| l.starts_with("autoland.rounds ")
                && l.ends_with("  3  (flake, deploy to change)")),
        "{text}"
    );

    // The flake rendering an option the schema doesn't declare fails it.
    let mut extra = tracked();
    extra.insert(
        "autoland.undeclared".into(),
        json!({"value": 1, "set": true, "default": 1}),
    );
    set(&mut cfg, extra);
    let err = command(&cfg, &["show".into()]).unwrap_err();
    assert!(err.starts_with("autoland.undeclared: "), "{err}");
    // So does one it declares that the flake doesn't render.
    let mut missing = tracked();
    missing.remove("autoland.rounds");
    set(&mut cfg, missing);
    let err = command(&cfg, &["show".into()]).unwrap_err();
    assert!(err.starts_with("autoland.rounds: declared"), "{err}");
    // And a usage record that can't be read is no "no hold".
    set(&mut cfg, tracked());
    fs::write(cfg.jobs.join(crate::usage::FILE), "{not json").unwrap();
    let err = command(&cfg, &["show".into()]).unwrap_err();
    assert!(err.contains(crate::usage::FILE), "{err}");
    fs::remove_file(cfg.jobs.join(crate::usage::FILE)).unwrap();
    // And an overlay a turn would refuse.
    set(&mut cfg, tracked());
    let mut edited: Value = serde_json::from_slice(&fs::read(&roles_file).unwrap()).unwrap();
    edited["routing"]["models"]["triage claude"]["effort"] = json!("enormous");
    fs::write(&roles_file, edited.to_string()).unwrap();
    let err = command(&cfg, &["show".into()]).unwrap_err();
    assert!(err.contains("doesn't offer effort enormous"), "{err}");
}

#[test]
fn the_schema_is_burrow_settings_own() {
    let (_d, mut cfg) = crate::usage::tests::rig();
    let got: Value = serde_json::from_str(&command(&cfg, &["schema".into()]).unwrap()).unwrap();
    assert_eq!(got, cfg.settings.as_ref().unwrap().live_schema().unwrap());
    cfg.settings = None;
    let static_got: Value =
        serde_json::from_str(&command(&cfg, &["schema".into()]).unwrap()).unwrap();
    assert_eq!(static_got, burrow_settings::schema::json_schema());
    assert!(command(&cfg, &["set".into()]).is_err());
}

#[test]
fn admission_reads_the_one_overlay_and_writes_without_a_tracked_document() {
    let (d, mut cfg) = crate::usage::tests::rig();
    let policy = burrow_settings::Config {
        overlay: d.path().join("overlay.json"),
        pipeline: crate::config::tests::JOBS.into(),
        allowed: vec!["sam/kept".into()],
        pipeline_repos: vec!["sam/pipeline".into()],
        ..Default::default()
    };
    cfg.settings = Some(policy.clone());
    cfg.tracked_settings = None;
    command(&cfg, &["pause".into(), "sam/kept".into()]).unwrap();
    assert!(!policy.allows("sam/kept").unwrap());
    set(&mut cfg, tracked());
    let until = crate::now() + 3600;
    command(&cfg, &["pipeline".into(), until.to_string()]).unwrap();
    let shown = show(&cfg);
    assert_eq!(
        shown["options"]["settings.repositoryOverrides"]["value"],
        json!({"sam/kept": false})
    );
    assert_eq!(shown["options"]["settings.pipelineUntil"]["value"], until);
    assert_eq!(
        shown["options"]["settings.repositoryOverrides"]["file"],
        json!(policy.overlay)
    );
    fs::write(&policy.overlay, "broken").unwrap();
    assert!(command(&cfg, &["show".into()]).is_err());
}
