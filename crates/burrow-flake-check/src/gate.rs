//! Flake output discovery and batched output evaluation helpers shared by
//! the planner (`src/planner/nix.rs`).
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

/// The plan, with no `indices`, or what each of those entries evaluates to,
/// in order, in one nix.
pub(crate) fn evaluate(flake: &Path, system: &str, indices: Option<&[usize]>) -> Command {
    let indices = indices.map_or_else(String::new, |is| {
        let list: Vec<String> = is.iter().map(usize::to_string).collect();
        format!("indices = [ {} ];", list.join(" "))
    });
    cmd(
        "nix",
        &[
            "eval",
            "--no-update-lock-file",
            "--option",
            "eval-cache",
            "false",
            "--apply",
            &format!("({PLAN}) {{ system = \"{system}\"; {indices} }}"),
            "--json",
            &format!("{}#.", s(flake)),
        ],
    )
}
