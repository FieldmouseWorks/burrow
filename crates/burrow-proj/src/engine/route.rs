//! What a turn's route asks of each engine on this machine: its meter and
//! hold. Where along the route the turn runs is the one resolver's
//! ([`burrow_settings::resolve`]), decided each time a turn starts or a run
//! of it is refused, by a script, never a model.
//!
//! An engine is short at PCT when it's out of usage (a hold its refusal
//! recorded, which needs no reading) or its fresh reading is at PCT; it has
//! room when nothing holds its run and its fresh reading says so. A missing,
//! malformed, future or stale reading proves neither: the first engine runs
//! as it stands, and no turn is moved onto an engine it can't vouch for. A
//! credit-metered engine is short with no key or no room by its meter.

use super::credit;
use crate::config::Config;
use crate::usage::login::Run;
use burrow_settings::resolve::HoldState;

/// The machine's per-engine meters and holds for one turn: each engine's own
/// meter snapshot (`<engine>.json`) and per-engine hold, plus the credit meter
/// for credit-metered engines, and whether the turn is sandboxed.
pub(crate) struct Live<'a> {
    pub cfg: &'a Config,
    pub sandboxed: bool,
    pub now: i64,
}

impl Live<'_> {
    /// Whether `engine` is held for this turn (discounting non-owner holds
    /// proven over by a fresh meter for that engine).
    fn held(&self, engine: &str) -> bool {
        let run = Run::new(engine, self.sandboxed);
        crate::usage::out_metered_for(self.cfg, &run).is_some()
    }

    /// A readable credential file for a credit-metered engine: none in a
    /// sandbox, and none missing, unreadable or empty.
    fn keyed(&self) -> bool {
        !self.sandboxed && credit::has_key(self.cfg.claude_api_key_file.as_deref())
    }

    fn reading(&self, engine: &str) -> Option<burrow_settings::meter::Snapshot> {
        burrow_settings::meter::Snapshot::read(self.cfg.meters.as_deref()?, engine, self.now as f64)
    }
}

impl HoldState for Live<'_> {
    fn short(&self, engine: &str, pct: f64) -> bool {
        if self.held(engine) {
            return true;
        }
        if self.cfg.uses_credit_meter(engine) {
            return !self.keyed()
                || credit::short(
                    self.cfg.credit_file().as_deref(),
                    &self.cfg.jobs,
                    pct,
                    self.now,
                );
        }
        self.reading(engine).is_some_and(|m| m.short(pct))
    }

    fn room(&self, engine: &str) -> bool {
        if self.held(engine) {
            return false;
        }
        if self.cfg.uses_credit_meter(engine) {
            return self.keyed()
                && credit::room(self.cfg.credit_file().as_deref(), &self.cfg.jobs, self.now);
        }
        self.reading(engine).is_some_and(|m| m.room())
    }
}

#[cfg(test)]
mod tests;
