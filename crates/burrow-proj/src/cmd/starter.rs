//! Require a routing role, a key and a join for unattended unit starts,
//! and a key and a join for any work the machine starts, while preserving
//! the ordinary CLI used in interactive shells and existing agent jobs, and
//! restrict lower pipeline layers to configured system service units.

use std::collections::BTreeMap;
use std::env;
use std::fs;

use burrow_settings::pipeline::Layer;

use super::New;
use crate::Fail;
use crate::config::Config;

const UNKEYED: &str = "proj run: work the machine starts (--pipeline, --owned, or from a machine unit) needs --key KEY --join, so a retried start joins the job it started";

/// Whether this run is a machine unit's: started by systemd, outside any
/// proj job, as against an interactive shell or a job's own agent.
fn machine_unit() -> bool {
    env::var_os("INVOCATION_ID").is_some()
        && !env::var_os("PROJ_JOB").is_some_and(|id| !id.is_empty())
}

/// A machine unit's `proj run` names the kind of work it is, which routes
/// it, and is work the machine starts ([`keyed`]): never the manual role,
/// which is work someone started by hand.
pub(super) fn check(new: &New) -> Result<(), Fail> {
    if !machine_unit() {
        return Ok(());
    }
    match new.role.as_deref() {
        None => Err(Fail::new(
            2,
            "proj run from a machine unit needs --role NAME",
        )),
        Some(role) if burrow_settings::registry::manual(role) => Err(Fail::new(
            2,
            format!(
                "proj run from a machine unit can't be --role {role}: a unit's work is the machine's"
            ),
        )),
        Some(_) => keyed(new),
    }
}

/// Work the machine starts is named before it starts, from what it's
/// about, and joins the job at work under that name (docs/CANON.md, Jobs
/// and admission): a start retried after an error past it (its record
/// unwritten, its id lost) joins the job it started, never a second
/// beside it. Refused, before any job is made, without both.
pub(super) fn keyed(new: &New) -> Result<(), Fail> {
    if new.key.is_some() && new.join {
        Ok(())
    } else {
        Err(Fail::new(2, UNKEYED))
    }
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
