use std::collections::BTreeMap;

use burrow_settings::pipeline::Layer;

use super::check_layer_with;
use crate::config::{Config, tests::example};

fn allowed() -> BTreeMap<String, Layer> {
    BTreeMap::from([("burrow-fix.service".into(), Layer::Proofs)])
}

#[test]
fn none_and_jobs_never_require_a_system_unit() {
    let empty = BTreeMap::new();
    let user_job =
        "0::/user.slice/user-1001.slice/user@1001.service/claude-jobs.slice/proj-web-1.service\n";
    for requested in [None, Some(Layer::Jobs)] {
        for in_job in [false, true] {
            check_layer_with(&empty, requested, Some(user_job), in_job).unwrap();
            check_layer_with(&empty, requested, None, in_job).unwrap();
        }
    }
}

#[test]
fn configured_system_unit_may_assign_its_own_layer_or_higher() {
    let map = allowed();
    for cg in [
        "0::/system.slice/burrow-fix.service\n",
        "0::/system.slice/burrow-fix.service/worker\n",
    ] {
        for layer in [Layer::Proofs, Layer::Review, Layer::Jobs] {
            check_layer_with(&map, Some(layer), Some(cg), false).unwrap();
        }
        for lower in [Layer::Train, Layer::Essential] {
            let fail = check_layer_with(&map, Some(lower), Some(cg), false).unwrap_err();
            assert_eq!(fail.code, 2, "{lower:?}");
        }
    }
}

#[test]
fn proj_job_user_units_and_spoofed_cgroups_cannot_assign_lower_layers() {
    let map = allowed();
    let cases = [
        (
            "0::/system.slice/burrow-fix.service\n",
            true,
            "PROJ_JOB set",
        ),
        (
            "0::/system.slice/other.service\n",
            false,
            "unconfigured system unit",
        ),
        (
            "0::/user.slice/user-1001.slice/user@1001.service/claude-jobs.slice/proj-web-1.service\n",
            true,
            "proj job",
        ),
        (
            "0::/user.slice/user-1001.slice/user@1001.service/claude-jobs.slice/proj-web-1.service\n",
            false,
            "proj job with PROJ_JOB cleared",
        ),
        (
            "0::/user.slice/user-1001.slice/user@1001.service/app.slice/burrow-fix.service\n",
            false,
            "spoofed user unit",
        ),
        (
            "0::/system.slice/burrow-fix.service.evil\n",
            false,
            "spoofed suffix",
        ),
        (
            "0::/system.slice/system-foo.slice/burrow-fix.service\n",
            false,
            "nested slice",
        ),
        (
            "1:name=systemd:/system.slice/burrow-fix.service\n",
            false,
            "cgroup v1",
        ),
        ("", false, "empty cgroup"),
    ];
    for (cg, in_job, label) in cases {
        for layer in [Layer::Train, Layer::Proofs, Layer::Review] {
            let fail = check_layer_with(&map, Some(layer), Some(cg), in_job).unwrap_err();
            assert_eq!(fail.code, 2, "{label} {layer:?}");
        }
    }
    for layer in [Layer::Train, Layer::Proofs, Layer::Review] {
        let fail = check_layer_with(&map, Some(layer), None, false).unwrap_err();
        assert_eq!(fail.code, 2, "missing cgroup {layer:?}");
    }
}

#[test]
fn essential_unit_entry_cannot_lower_job_layer() {
    let map = BTreeMap::from([("burrow-fix.service".into(), Layer::Essential)]);
    for layer in [Layer::Essential, Layer::Train, Layer::Proofs, Layer::Review] {
        let fail = check_layer_with(
            &map,
            Some(layer),
            Some("0::/system.slice/burrow-fix.service\n"),
            false,
        )
        .unwrap_err();
        assert_eq!(fail.code, 2, "{layer:?}");
    }
}

#[test]
fn config_deserializes_layer_units() {
    let mut raw = example();
    raw["layerUnits"] = serde_json::json!({ "burrow-fix.service": "proofs" });
    let cfg: Config = serde_json::from_value(raw).unwrap();
    assert_eq!(
        cfg.layer_units,
        BTreeMap::from([("burrow-fix.service".into(), Layer::Proofs)])
    );
}
