//! Require a routing role for unattended unit starts, while preserving the
//! ordinary CLI used in interactive shells and existing agent jobs, and
//! restrict lower pipeline layers to configured system service units.

use std::collections::BTreeMap;
use std::env;
use std::fs;

use burrow_settings::pipeline::Layer;

use crate::Fail;
use crate::config::Config;

pub(super) fn check(role: Option<&str>) -> Result<(), Fail> {
    if role.is_some()
        || env::var_os("INVOCATION_ID").is_none()
        || env::var_os("PROJ_JOB").is_some_and(|id| !id.is_empty())
    {
        return Ok(());
    }
    Err(Fail::new(
        2,
        "proj run from a machine unit needs --role NAME",
    ))
}

/// Restrict `--layer` values below `jobs` to configured systemd system units
/// outside any `proj` job, verified against kernel-enforced cgroup paths.
pub(super) fn check_layer(cfg: &Config, requested: Option<Layer>) -> Result<(), Fail> {
    let cgroup = fs::read_to_string("/proc/self/cgroup").ok();
    let in_job = env::var_os("PROJ_JOB").is_some_and(|id| !id.is_empty());
    check_layer_with(&cfg.layer_units, requested, cgroup.as_deref(), in_job)
}

pub(super) fn check_layer_with(
    allowed_units: &BTreeMap<String, Layer>,
    requested: Option<Layer>,
    cgroup: Option<&str>,
    in_job: bool,
) -> Result<(), Fail> {
    let Some(layer) = requested else {
        return Ok(());
    };
    if layer == Layer::Jobs {
        return Ok(());
    }
    let allowed = if in_job {
        None
    } else {
        cgroup
            .and_then(system_service_unit)
            .and_then(|unit| allowed_units.get(unit).copied())
            .filter(|&allowed| allowed != Layer::Essential)
    };
    if allowed.is_some_and(|allowed| allowed <= layer) {
        return Ok(());
    }
    Err(Fail::new(
        2,
        "proj run --layer: only configured system units may assign a layer below jobs",
    ))
}

fn system_service_unit(cgroup: &str) -> Option<&str> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let unit = path.strip_prefix("/system.slice/")?.split('/').next()?;
    unit.ends_with(".service").then_some(unit)
}

#[cfg(test)]
#[path = "starter_tests.rs"]
mod tests;
