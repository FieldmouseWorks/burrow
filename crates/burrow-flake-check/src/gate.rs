//! Flake output discovery and single-output evaluation helpers shared by the
//! planner (`src/planner/nix.rs`).
use super::plan::PLAN;
use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
pub(crate) struct Plan {
    #[serde(default)]
    pub(crate) other: Vec<String>,
    #[serde(default)]
    pub(crate) unknown: Vec<String>,
    #[serde(default)]
    pub(crate) entries: Vec<PlanEntry>,
}

#[derive(Deserialize)]
pub(crate) struct PlanEntry {
    pub(crate) what: String,
    #[serde(default)]
    pub(crate) check: bool,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) nixos: bool,
}

#[derive(Deserialize)]
pub(crate) struct EvalOut {
    #[serde(default)]
    pub(crate) drv: Option<String>,
}

pub(crate) fn evaluate(flake: &Path, system: &str, entry: &str) -> Command {
    cmd(
        "nix",
        &[
            "eval",
            "--no-update-lock-file",
            "--option",
            "eval-cache",
            "false",
            "--apply",
            &format!("({PLAN}) {{ system = \"{system}\"; {entry} }}"),
            "--json",
            &format!("{}#.", s(flake)),
        ],
    )
}
