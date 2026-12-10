//! The engine, model and effort a look judges `repo` with: the judging
//! role's live route and tuning by the one resolver
//! ([`burrow_settings::resolve`]), held to the flow's choice, the engine
//! surfaces this judge has, and what the engine offers, settled against the
//! settings' catalog and what the flow negotiated.

use crate::EngineConfig;
use burrow_settings::resolve::{ResolveInput, Unmetered, settle};
use burrow_settings::roles::InForce;
use conary_core::plugin::Request;
use std::collections::BTreeMap;

/// What a look runs on: its engine, model, effort and engine surface.
pub(crate) type Choice = (String, String, Option<String>, EngineConfig);

/// The engine, model and effort ROLE judges REPO with by the settings in
/// force, verifying that the live route, the request's choice, the engine
/// surfaces this judge has and what the engine offers agree.
pub(crate) fn resolve(
    in_force: &InForce,
    role: &str,
    repo: &str,
    request: &Request,
    engines: &BTreeMap<String, EngineConfig>,
) -> Result<Choice, String> {
    // A look runs on the role's engine as it stands: its holds and meters
    // are the flow's to weigh, never a look's.
    let resolved = burrow_settings::resolve::resolve(
        in_force,
        &ResolveInput {
            role,
            repo: Some(repo),
            ..Default::default()
        },
        &Unmetered,
    )?;
    let engine = resolved.engine;
    let engine_cfg = engines.get(&engine).cloned().ok_or_else(|| {
        let have: Vec<&str> = engines.keys().map(String::as_str).collect();
        format!(
            "the {role} role for {repo} routes to {engine}, which has no configured judge engine surface (configured: {})",
            if have.is_empty() {
                "none".to_owned()
            } else {
                have.join(", ")
            }
        )
    })?;
    let choice = request.execution.as_ref().and_then(|e| e.choice.as_ref());
    if let Some(c) = choice
        && c.engine != engine
    {
        return Err(format!(
            "the flow chose engine {}, while the {role} role for {repo} routes to {engine}",
            c.engine
        ));
    }
    let model = choice
        .and_then(|c| c.model.clone())
        .or(resolved.model)
        .ok_or("the flow chose no model and live settings name none")?;
    let effort = match choice {
        Some(c) => c.effort.clone(),
        None => resolved.effort,
    };
    settle(&engine, Some(&model), effort.as_deref(), in_force)?;
    if let Some(neg) = &request.negotiated {
        if neg.by.engine != engine {
            return Err(format!(
                "negotiated engine {} disagrees with live route {engine}",
                neg.by.engine
            ));
        }
        settle(&engine, Some(&model), effort.as_deref(), &neg.offers)
            .map_err(|e| format!("negotiated offers refuse it: {e}"))?;
    }
    Ok((engine, model, effort, engine_cfg))
}

#[cfg(test)]
#[path = "look_resolve_tests.rs"]
mod tests;
