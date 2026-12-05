//! Role routing, per-engine meter/hold inspection, local usage-refusal
//! memory, and tuning resolution for `burrow-reviewer`.

use crate::reviewer::config::{Config, EngineConfig};
use burrow_settings::roles::{InForce, Route};
use burrow_usage_reset::meter::Snapshot;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

const UNSAID_SECS: i64 = 3600;
const HOLDS_FILE: &str = ".usage-holds.json";
const LEGACY_HOLDS_FILE: &str = ".usage.json";
const LEGACY_OWNER_PREFIX: &str = ".usage-owner-";

/// Resolved engine, optional model/effort, and engine surface for one look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRole {
    pub engine: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub config: EngineConfig,
}

#[derive(Debug, Clone, Copy)]
struct LocalHold {
    at: i64,
    until: i64,
}

/// In-memory per-engine refusal holds recorded when a look unit exits `2`
/// (`EXIT_REFUSED_USAGE`), cleared on success or superseded by a fresh meter.
#[derive(Default)]
pub struct Refusals(Mutex<BTreeMap<String, LocalHold>>);

impl Refusals {
    /// Record an in-memory hold for `engine` lasting [`UNSAID_SECS`] seconds.
    pub fn record(&self, engine: &str, now: i64) {
        self.0.lock().unwrap().insert(
            engine.to_owned(),
            LocalHold {
                at: now,
                until: now.saturating_add(UNSAID_SECS),
            },
        );
    }

    /// Clear any recorded hold for `engine` after a successful look.
    pub fn clear(&self, engine: &str) {
        self.0.lock().unwrap().remove(engine);
    }

    /// Whether `engine` currently has an active unrecovered local refusal hold.
    pub fn active(&self, engine: &str, meters: Option<&Path>, now: i64) -> bool {
        let guard = self.0.lock().unwrap();
        let Some(hold) = guard.get(engine).copied() else {
            return false;
        };
        drop(guard);
        now < hold.until && !meter_recovered(meters, engine, hold.at, now)
    }
}

/// Read-only view of one hold entry written by `burrow-proj` (ignores unknown
/// fields so future store additions never break reviewer routing).
#[derive(Debug, Clone, Deserialize)]
struct HoldRecord {
    #[serde(default)]
    owner: bool,
    until: i64,
    #[serde(default)]
    job: String,
    at: i64,
    #[serde(default)]
    back: Option<i64>,
    #[serde(default)]
    last: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct HoldStore {
    holds: BTreeMap<String, HoldRecord>,
}

fn meter_recovered(meters: Option<&Path>, engine: &str, refused_at: i64, now: i64) -> bool {
    let Some(dir) = meters else {
        return false;
    };
    Snapshot::read(dir, engine, now as f64)
        .is_some_and(|m| m.room() && m.requested_at.is_some_and(|req| req > refused_at as f64))
}

fn read_holds(dir: Option<&Path>) -> BTreeMap<String, HoldRecord> {
    let Some(dir) = dir else {
        return BTreeMap::new();
    };
    if let Ok(bytes) = fs::read(dir.join(HOLDS_FILE))
        && let Ok(store) = serde_json::from_slice::<HoldStore>(&bytes)
    {
        return store.holds;
    }
    let Ok(bytes) = fs::read(dir.join(LEGACY_HOLDS_FILE)) else {
        return BTreeMap::new();
    };
    if let Ok(store) = serde_json::from_slice::<HoldStore>(&bytes) {
        return store.holds;
    }
    let Ok(mut legacy) = serde_json::from_slice::<HoldRecord>(&bytes) else {
        return BTreeMap::new();
    };
    let is_owner_mirror = legacy
        .job
        .strip_prefix(LEGACY_OWNER_PREFIX)
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()));
    if is_owner_mirror {
        legacy.owner = true;
        BTreeMap::from([("*".to_owned(), legacy)])
    } else {
        BTreeMap::from([("claude".to_owned(), legacy)])
    }
}

/// Abstract per-engine meter/availability queries for deterministic routing tests.
pub trait Meters {
    /// Proven short at `pct` (active hold or fresh meter reading >= `pct`).
    fn short(&self, engine: &str, pct: f64) -> bool;
    /// Proven room for a look now (unheld and fresh meter reports room).
    fn room(&self, engine: &str) -> bool;
    /// Whether this reviewer instance has both an engine surface and unit manager.
    fn configured(&self, engine: &str) -> bool;
}

/// Live meter/hold view combining `burrow-usage-reset` meters, `burrow-proj`
/// hold files, and in-memory refusal holds.
pub struct LiveMeters<'a> {
    pub meters: Option<&'a Path>,
    holds: &'a BTreeMap<String, HoldRecord>,
    pub refusals: &'a Refusals,
    pub engines: &'a BTreeMap<String, EngineConfig>,
    pub has_unit: &'a dyn Fn(&str) -> bool,
    pub now: i64,
}

impl LiveMeters<'_> {
    fn held(&self, engine: &str) -> bool {
        if self.refusals.active(engine, self.meters, self.now) {
            return true;
        }
        if self
            .holds
            .get("*")
            .is_some_and(|h| h.back.is_none() && h.until > self.now)
        {
            return true;
        }
        let Some(h) = self
            .holds
            .get(engine)
            .filter(|h| h.back.is_none() && h.until > self.now)
        else {
            return false;
        };
        if h.owner {
            return true;
        }
        let refused_at = h.last.unwrap_or(h.at);
        !meter_recovered(self.meters, engine, refused_at, self.now)
    }

    fn reading(&self, engine: &str) -> Option<Snapshot> {
        Snapshot::read(self.meters?, engine, self.now as f64)
    }
}

impl Meters for LiveMeters<'_> {
    fn short(&self, engine: &str, pct: f64) -> bool {
        if self.held(engine) {
            return true;
        }
        self.reading(engine).is_some_and(|m| m.short(pct))
    }

    fn room(&self, engine: &str) -> bool {
        if self.held(engine) {
            return false;
        }
        self.reading(engine).is_some_and(|m| m.room())
    }

    fn configured(&self, engine: &str) -> bool {
        self.engines.contains_key(engine) && (self.has_unit)(engine)
    }
}

fn chain_entries(route: &Route) -> Vec<(&str, Option<f64>)> {
    std::iter::once(route.engine.as_str())
        .chain(route.over.iter().map(|h| h.engine.as_str()))
        .zip(route.over.iter().map(|h| Some(h.pct)).chain([None]))
        .collect()
}

/// Select the initial engine along `route`, matching `burrow-proj`'s route
/// precedence:
/// 1. First hop not short at its own threshold that can run (primary without a
///    100%-short/hold block; fallbacks requiring configured surface + proven room);
/// 2. Else first hop that can run at all;
/// 3. Else the primary engine `route.engine`.
pub fn pick_initial<'a>(route: &'a Route, meters: &impl Meters) -> &'a str {
    let chain = chain_entries(route);
    let runs = |i: usize, e: &str| {
        if i == 0 {
            !meters.short(e, 100.0)
        } else {
            meters.configured(e) && meters.room(e)
        }
    };
    let under = |e: &str, pct: Option<f64>| pct.is_none_or(|p| !meters.short(e, p));
    chain
        .iter()
        .enumerate()
        .find(|(i, (e, pct))| runs(*i, e) && under(e, *pct))
        .or_else(|| chain.iter().enumerate().find(|(i, (e, _))| runs(*i, e)))
        .map_or(route.engine.as_str(), |(_, (e, _))| *e)
}

/// Select the next fallback engine along `route` after an attempted engine
/// exited with usage refusal (`EXIT_REFUSED_USAGE`). Skips `tried` and
/// unconfigured engines, preferring engines with proven room and under their
/// threshold, then proven room, then unheld/unexhausted configured fallbacks.
pub fn pick_fallback<'a>(
    route: &'a Route,
    meters: &impl Meters,
    tried: &[String],
) -> Option<&'a str> {
    let candidates: Vec<(&'a str, Option<f64>)> = chain_entries(route)
        .into_iter()
        .filter(|(e, _)| !tried.iter().any(|t| t == e) && meters.configured(e))
        .collect();
    let under = |e: &str, pct: Option<f64>| pct.is_none_or(|p| !meters.short(e, p));
    candidates
        .iter()
        .find(|(e, pct)| meters.room(e) && under(e, *pct))
        .or_else(|| candidates.iter().find(|(e, _)| meters.room(e)))
        .or_else(|| candidates.iter().find(|(e, _)| !meters.short(e, 100.0)))
        .map(|(e, _)| *e)
}

/// Resolve and validate tuning (`model`, `effort`) and configured surface for
/// `engine` under `role` / `repo`.
pub fn resolve_for_engine<U>(
    in_force: &InForce,
    role: &str,
    repo: &str,
    engine: &str,
    engines: &BTreeMap<String, EngineConfig>,
    units: &BTreeMap<String, U>,
) -> Result<ResolvedRole, String> {
    let config = engines.get(engine).cloned().ok_or_else(|| {
        format!("role {role} for {repo} routes to {engine}, which has no configured engine surface")
    })?;
    if !units.contains_key(engine) {
        return Err(format!(
            "no look unit manager configured for engine {engine}"
        ));
    }
    let tuning = in_force.tuning(role, Some(repo), engine);
    in_force.validate_choice(engine, tuning.model.as_deref(), tuning.effort.as_deref())?;
    let model = match (&tuning.model, &tuning.effort) {
        (Some(m), _) => Some(m.clone()),
        (None, None) => None,
        (None, Some(effort)) => match in_force.plugin_models.get(engine) {
            Some(models)
                if models.len() == 1 && models[0].efforts.iter().any(|ef| ef == effort) =>
            {
                Some(models[0].id.clone())
            }
            _ => {
                return Err(format!(
                    "{engine} requires a model to select effort {effort:?}"
                ));
            }
        },
    };
    Ok(ResolvedRole {
        engine: engine.to_owned(),
        model,
        effort: tuning.effort,
        config,
    })
}

/// Resolve the initial engine and tuning for a look on `repo`.
pub fn resolve_initial<U>(
    cfg: &Config,
    units: &BTreeMap<String, U>,
    refusals: &Refusals,
    repo: &str,
    now: i64,
) -> Result<ResolvedRole, String> {
    let in_force = cfg.settings.role_view()?.in_force;
    let route = in_force.route(&cfg.role, Some(repo));
    let holds = read_holds(cfg.usage_holds.as_deref());
    let meters = LiveMeters {
        meters: cfg.meters.as_deref(),
        holds: &holds,
        refusals,
        engines: &cfg.engines,
        has_unit: &|e| units.contains_key(e),
        now,
    };
    let engine = pick_initial(route, &meters);
    resolve_for_engine(&in_force, &cfg.role, repo, engine, &cfg.engines, units)
}

/// Resolve the next configured fallback engine and tuning after `tried` engines
/// refused for usage on `repo`.
pub fn resolve_fallback<U>(
    cfg: &Config,
    units: &BTreeMap<String, U>,
    refusals: &Refusals,
    repo: &str,
    tried: &[String],
    now: i64,
) -> Result<Option<ResolvedRole>, String> {
    let in_force = cfg.settings.role_view()?.in_force;
    let route = in_force.route(&cfg.role, Some(repo));
    let holds = read_holds(cfg.usage_holds.as_deref());
    let meters = LiveMeters {
        meters: cfg.meters.as_deref(),
        holds: &holds,
        refusals,
        engines: &cfg.engines,
        has_unit: &|e| units.contains_key(e),
        now,
    };
    let Some(engine) = pick_fallback(route, &meters, tried) else {
        return Ok(None);
    };
    resolve_for_engine(&in_force, &cfg.role, repo, engine, &cfg.engines, units).map(Some)
}

/// Validate that `looked` reports the expected engine and a permitted model.
pub fn validate_looked_model(
    resolved: &ResolvedRole,
    looked: &crate::reviewer::worker::Looked,
) -> Result<(), String> {
    let valid_model = match resolved.model.as_deref() {
        Some(expected) => looked.model.as_deref() == Some(expected),
        None => looked
            .model
            .as_deref()
            .is_none_or(|m| !m.trim().is_empty() && burrow_settings::roles::plain(m)),
    };
    if looked.engine != resolved.engine || !valid_model {
        return Err(format!(
            "look answered as {}/{:?} instead of {}/{:?}",
            looked.engine, looked.model, resolved.engine, resolved.model
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "route_tests.rs"]
mod tests;
