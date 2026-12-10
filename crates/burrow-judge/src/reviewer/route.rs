//! Per-engine meter/hold inspection and local usage-refusal memory for
//! `burrow-reviewer`: what its looks read of each engine's usage. Where a
//! look runs, and its model and effort, are the one resolver's
//! ([`burrow_settings::resolve`]).

use crate::reviewer::config::{Config, EngineConfig};
use burrow_settings::meter::Snapshot;
use burrow_settings::resolve::{self, HoldState, ResolveInput, settle};
use burrow_settings::roles::InForce;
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

/// A look moves along its route only onto an engine this reviewer has both
/// an engine surface and a look unit manager for.
impl HoldState for LiveMeters<'_> {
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

    fn runs_here(&self, engine: &str) -> bool {
        self.engines.contains_key(engine) && (self.has_unit)(engine)
    }
}

/// Where a look on REPO runs by the one resolver, and the role's model and
/// effort on it settled against the settings' catalog: starting (TRIED
/// empty), or moving on after the engines in TRIED refused it for usage.
/// None only after a refusal, when nothing on the route may take it.
pub fn pick<U>(
    in_force: &InForce,
    role: &str,
    repo: &str,
    tried: &[String],
    holds: &impl HoldState,
    engines: &BTreeMap<String, EngineConfig>,
    units: &BTreeMap<String, U>,
) -> Result<Option<ResolvedRole>, String> {
    let resolved = resolve::resolve(
        in_force,
        &ResolveInput {
            role,
            repo: Some(repo),
            pin: None,
            refused: tried,
        },
        holds,
    )?;
    // Starting, the first engine runs even when nothing may take the look:
    // it fails there rather than waiting.
    if resolved.waits && !tried.is_empty() {
        return Ok(None);
    }
    let engine = resolved.engine;
    let config = engines.get(&engine).cloned().ok_or_else(|| {
        format!("role {role} for {repo} routes to {engine}, which has no configured engine surface")
    })?;
    if !units.contains_key(&engine) {
        return Err(format!(
            "no look unit manager configured for engine {engine}"
        ));
    }
    let (model, effort) = settle(
        &engine,
        resolved.model.as_deref(),
        resolved.effort.as_deref(),
        in_force,
    )?;
    Ok(Some(ResolvedRole {
        engine,
        model,
        effort,
        config,
    }))
}

/// [`pick`] by the live settings, meters, holds and this reviewer's own
/// refusals.
fn live<U>(
    cfg: &Config,
    units: &BTreeMap<String, U>,
    refusals: &Refusals,
    repo: &str,
    tried: &[String],
    now: i64,
) -> Result<Option<ResolvedRole>, String> {
    let in_force = cfg.settings.role_view()?.in_force;
    let holds = read_holds(cfg.usage_holds.as_deref());
    let meters = LiveMeters {
        meters: cfg.meters.as_deref(),
        holds: &holds,
        refusals,
        engines: &cfg.engines,
        has_unit: &|e| units.contains_key(e),
        now,
    };
    pick(
        &in_force,
        &cfg.role,
        repo,
        tried,
        &meters,
        &cfg.engines,
        units,
    )
}

/// Resolve the initial engine and tuning for a look on `repo`.
pub fn resolve_initial<U>(
    cfg: &Config,
    units: &BTreeMap<String, U>,
    refusals: &Refusals,
    repo: &str,
    now: i64,
) -> Result<ResolvedRole, String> {
    live(cfg, units, refusals, repo, &[], now)?
        .ok_or_else(|| format!("no engine on the {} role's route for {repo}", cfg.role))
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
    live(cfg, units, refusals, repo, tried, now)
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
