//! The one runtime resolver: which engine, model and effort a role's work
//! runs on now, for proj's turns, the reviewer's looks and the judge's
//! looks. A role key picks the route and the tuning
//! ([`crate::roles::best_entry`]: a named role over `*`, then a repo's key
//! over the bare one); a pin starts the route where it names its engine; the
//! caller's holds and meters ([`HoldState`]) say which engine along it may
//! take the work now; and [`settle`] holds a model and effort to what an
//! engine offers, as Conary's `Offers::allows` does. Nothing here reads a
//! file: the caller reads its holds and meters, and this decides.
//!
//! The rule it decides by is `docs/settings.md`'s, for work that's starting.
//! A reviewer's look moving on after a refusal ([`ResolveInput::refused`])
//! keeps an order of its own (burrow#2025).

use crate::roles::{InForce, Route, retired_engine, valid_engine_name};
use conary_core::plugin::Offers;

#[cfg(any(test, feature = "parity"))]
pub mod parity;

/// What the caller reads of each engine's usage: its holds and its meters.
pub trait HoldState {
    /// Proven short at PCT: out of usage (a hold), or a fresh reading at PCT.
    fn short(&self, engine: &str, pct: f64) -> bool;
    /// Proven room for a run on it now: nothing holds it, and a fresh
    /// reading says so.
    fn room(&self, engine: &str) -> bool;
    /// Whether this caller can run ENGINE at all: the reviewer only where it
    /// has an engine surface and a look unit. It never stops the route's
    /// first engine from starting, only a move onto another.
    fn runs_here(&self, _engine: &str) -> bool {
        true
    }
}

/// No holds and no meters: nothing is short and nothing proves room, so the
/// route's first engine, or its pin, takes the work. For a caller that runs
/// the role's one engine as it stands (the judge's looks).
pub struct Unmetered;

impl HoldState for Unmetered {
    fn short(&self, _engine: &str, _pct: f64) -> bool {
        false
    }

    fn room(&self, _engine: &str) -> bool {
        false
    }
}

/// What to resolve.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResolveInput<'a> {
    pub role: &'a str,
    /// The repository the work is admitted for: its keys win over the bare
    /// ones, matched case-insensitively.
    pub repo: Option<&'a str>,
    /// The engine the work is pinned to (an issue's label): the route is
    /// taken from where it names that engine, and a pin it doesn't name runs
    /// alone. A pin naming a removed plugin takes the fallback recorded at
    /// its removal ([`InForce::fallback_for`]).
    pub pin: Option<&'a str>,
    /// The engines that already refused this work for usage: a reviewer's
    /// look moving on. Empty, the work is starting.
    pub refused: &'a [String],
}

/// The engine the work runs on now, and the role's model and effort on it as
/// the settings name them (none: the engine's own). [`settle`] holds them to
/// an offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub engine: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The pin named a removed plugin, and the fallback recorded at its
    /// removal runs instead.
    pub fell_back: bool,
    /// No engine along the route may take the work now: ENGINE is the
    /// route's first (or the pin), whose work waits for it.
    pub waits: bool,
}

/// Where ROLE's work in REPO runs now, by the settings in force and the
/// caller's holds and meters.
pub fn resolve(
    in_force: &InForce,
    input: &ResolveInput<'_>,
    holds: &impl HoldState,
) -> Result<Resolved, String> {
    let route = in_force.route(input.role, input.repo);
    for name in route.engines() {
        engine_name(name)?;
    }
    let (pin, fell_back) = match input.pin {
        Some(pin) => {
            engine_name(pin)?;
            match in_force.fallback_for(pin) {
                Some(fallback) => (Some(fallback), true),
                None => (Some(pin), false),
            }
        }
        None => (None, false),
    };
    let (engine, waits) = pick(route, pin, input.refused, holds);
    let tuning = in_force.tuning(input.role, input.repo, engine);
    Ok(Resolved {
        engine: engine.to_owned(),
        model: tuning.model,
        effort: tuning.effort,
        fell_back,
        waits,
    })
}

/// The engine ROUTE runs the work on now, from PIN when the route names it,
/// and whether nothing along it may take the work.
fn pick<'r, H: HoldState>(
    route: &'r Route,
    pin: Option<&'r str>,
    refused: &[String],
    holds: &H,
) -> (&'r str, bool) {
    // Each engine, with the percent past which the route goes on beyond it:
    // the next hop's. The last has none.
    let mut chain: Vec<(&str, Option<f64>)> = route
        .engines()
        .zip(route.over.iter().map(|hop| Some(hop.pct)).chain([None]))
        .collect();
    if let Some(pin) = pin {
        let Some(at) = chain.iter().position(|(e, _)| *e == pin) else {
            return (pin, false);
        };
        chain.drain(..at);
    }
    let first = chain[0].0;
    let under = |e: &str, pct: Option<f64>| pct.is_none_or(|p| !holds.short(e, p));
    let found = if refused.is_empty() {
        // 1. the first engine not short at its own threshold that may run:
        //    the first by not being proven out of usage, each after it by
        //    proven room where the caller can run it;
        // 2. else the first that may run at all;
        // 3. else the first, whose work waits for it.
        let runs = |i: usize, e: &str| {
            if i == 0 {
                !holds.short(e, 100.0)
            } else {
                holds.runs_here(e) && holds.room(e)
            }
        };
        chain
            .iter()
            .enumerate()
            .find(|(i, (e, pct))| runs(*i, e) && under(e, *pct))
            .or_else(|| chain.iter().enumerate().find(|(i, (e, _))| runs(*i, e)))
            .map(|(_, (e, _))| *e)
    } else {
        // A look moving on after its refusals, among the engines it hasn't
        // tried and can run: room under its threshold, then room, then any
        // not proven out of usage (burrow#2025).
        let left: Vec<&(&str, Option<f64>)> = chain
            .iter()
            .filter(|(e, _)| !refused.iter().any(|r| r == e) && holds.runs_here(e))
            .collect();
        left.iter()
            .find(|(e, pct)| holds.room(e) && under(e, *pct))
            .or_else(|| left.iter().find(|(e, _)| holds.room(e)))
            .or_else(|| left.iter().find(|(e, _)| !holds.short(e, 100.0)))
            .map(|(e, _)| *e)
    };
    found.map_or((first, true), |e| (e, false))
}

fn engine_name(name: &str) -> Result<(), String> {
    if valid_engine_name(name) && !retired_engine(name) {
        Ok(())
    } else {
        Err(format!("unknown engine {name}"))
    }
}

/// What models, each with the efforts it takes, work may ask of an engine.
pub trait Catalog {
    /// Whether work may ask ENGINE for MODEL at EFFORT (none: the model's
    /// own), and why not.
    fn check(&self, engine: &str, model: &str, effort: Option<&str>) -> Result<(), String>;
    /// The model an effort alone selects on ENGINE: its only one.
    fn sole(&self, engine: &str) -> Option<&str>;
}

/// What a plugin described, as Conary negotiated it.
impl Catalog for Offers {
    fn check(&self, engine: &str, model: &str, effort: Option<&str>) -> Result<(), String> {
        if self.allows(Some(model), effort) {
            return Ok(());
        }
        Err(format!(
            "{engine} plugin does not offer model {model:?}{}",
            effort.map_or(String::new(), |e| format!(" with effort {e:?}"))
        ))
    }

    fn sole(&self, _engine: &str) -> Option<&str> {
        match self.models.as_slice() {
            [only] => Some(&only.id),
            _ => None,
        }
    }
}

/// What the settings offer an engine: an installed plugin's own catalog,
/// model by model, or the models and efforts `proj.engineOffers` lists.
impl Catalog for InForce {
    fn check(&self, engine: &str, model: &str, effort: Option<&str>) -> Result<(), String> {
        self.validate_choice(engine, Some(model), effort)
    }

    /// Only an installed plugin's catalog names a model an effort alone
    /// selects: `proj.engineOffers`' own lists say nothing of which model
    /// takes which effort.
    fn sole(&self, engine: &str) -> Option<&str> {
        match self.plugin_models.get(engine)?.as_slice() {
            [only] => Some(&only.id),
            _ => None,
        }
    }
}

/// MODEL and EFFORT as ENGINE runs them by CATALOG: none and none is the
/// engine's own; a model must be offered at that effort; an effort alone
/// selects the catalog's only model, and is refused where there's more than
/// one, or none.
pub fn settle(
    engine: &str,
    model: Option<&str>,
    effort: Option<&str>,
    catalog: &impl Catalog,
) -> Result<(Option<String>, Option<String>), String> {
    match (model, effort) {
        (None, None) => Ok((None, None)),
        (Some(model), effort) => {
            catalog.check(engine, model, effort)?;
            Ok((Some(model.to_owned()), effort.map(str::to_owned)))
        }
        (None, Some(effort)) => {
            let Some(model) = catalog.sole(engine) else {
                return Err(format!(
                    "{engine} requires a model to select effort {effort:?}"
                ));
            };
            catalog.check(engine, model, Some(effort))?;
            Ok((Some(model.to_owned()), Some(effort.to_owned())))
        }
    }
}

#[cfg(test)]
mod tests;
