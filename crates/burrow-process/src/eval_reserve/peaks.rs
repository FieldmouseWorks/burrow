//! Learned evaluation memory peaks and per-UID dynamic coalescing.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

/// Recent peak samples kept per evaluation key.
pub(super) const PEAK_WINDOW: usize = 16;
/// Distinct evaluation keys a single dynamic UID may introduce per coalescing window.
pub(super) const MAX_PEAK_KEYS_PER_DYNAMIC_UID: usize = 12;
/// Coalescing window for dynamic-UID peak updates on the same key (10 minutes).
pub(super) const DYNAMIC_PEAK_COALESCE_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct PeakEntry {
    pub(super) recent: Vec<i128>,
    pub(super) max: i128,
    pub(super) updated_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct PeakFile {
    pub(super) peaks: BTreeMap<String, PeakEntry>,
}

impl PeakFile {
    pub(super) fn expected(&self, key: &str, floor: i128) -> Option<i128> {
        let entry = self.peaks.get(key)?;
        (!entry.recent.is_empty()).then(|| entry.max.max(floor))
    }

    pub(super) fn record(&mut self, key: &str, peak: i128, floor: i128, now: u64) {
        let entry = self.peaks.entry(key.to_owned()).or_default();
        entry.recent.push(peak.max(floor));
        if entry.recent.len() > PEAK_WINDOW {
            let drop_count = entry.recent.len() - PEAK_WINDOW;
            entry.recent.drain(..drop_count);
        }
        entry.max = entry.recent.iter().copied().max().unwrap_or(floor);
        entry.updated_ms = now;
    }

    /// Raises an in-window sample for `key` from `prev` to `peak`, updating in
    /// place when `prev` is still in `recent` so repeated runs do not flush
    /// prior history out of [`PEAK_WINDOW`].
    pub(super) fn raise_sample(
        &mut self,
        key: &str,
        prev: i128,
        peak: i128,
        floor: i128,
        now: u64,
    ) {
        let sample = peak.max(floor);
        let Some(entry) = self.peaks.get_mut(key) else {
            self.record(key, sample, floor, now);
            return;
        };
        if let Some(pos) = entry.recent.iter().rposition(|&v| v == prev) {
            entry.recent[pos] = sample;
            entry.max = entry.recent.iter().copied().max().unwrap_or(floor);
            entry.updated_ms = now;
        } else {
            self.record(key, sample, floor, now);
        }
    }

    pub(super) fn evict_oldest(&mut self) {
        if let Some(oldest) = self
            .peaks
            .iter()
            .min_by_key(|(_, entry)| entry.updated_ms)
            .map(|(k, _)| k.clone())
        {
            self.peaks.remove(&oldest);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct DynamicPeakSlot {
    window_start_ms: u64,
    peak: i128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DynamicPeakPlan {
    Noop,
    Raise { prev: i128 },
    Append,
}

/// Coalesces repeated `RecordPeak` updates from a `DynamicUser` UID per
/// `(uid, key)` within [`DYNAMIC_PEAK_COALESCE_MS`] and caps distinct keys per
/// dynamic UID per window so long gates keep learning high peaks without
/// flushing [`PEAK_WINDOW`] or polluting `peaks.json`.
#[derive(Default)]
pub(super) struct DynamicPeakLimiter {
    slots: HashMap<u32, HashMap<String, DynamicPeakSlot>>,
}

impl DynamicPeakLimiter {
    fn prune_expired(&mut self, now: u64) {
        self.slots.retain(|_, per_key| {
            per_key.retain(|_, slot| {
                now.saturating_sub(slot.window_start_ms) < DYNAMIC_PEAK_COALESCE_MS
            });
            !per_key.is_empty()
        });
    }

    pub(super) fn plan(
        &mut self,
        uid: u32,
        key: &str,
        bounded: i128,
        key_present: bool,
        now: u64,
    ) -> Result<DynamicPeakPlan, &'static str> {
        self.prune_expired(now);
        if let Some(slot) = self.slots.get(&uid).and_then(|m| m.get(key)).copied() {
            return Ok(if !key_present {
                DynamicPeakPlan::Append
            } else if bounded > slot.peak {
                DynamicPeakPlan::Raise { prev: slot.peak }
            } else {
                DynamicPeakPlan::Noop
            });
        }
        if self
            .slots
            .get(&uid)
            .is_some_and(|m| m.len() >= MAX_PEAK_KEYS_PER_DYNAMIC_UID)
        {
            return Err("dynamic user evaluation peak key limit reached");
        }
        Ok(DynamicPeakPlan::Append)
    }

    pub(super) fn commit(
        &mut self,
        uid: u32,
        key: &str,
        plan: DynamicPeakPlan,
        bounded: i128,
        now: u64,
    ) {
        match plan {
            DynamicPeakPlan::Noop => {}
            DynamicPeakPlan::Raise { .. } => {
                if let Some(slot) = self.slots.get_mut(&uid).and_then(|m| m.get_mut(key)) {
                    slot.peak = bounded;
                }
            }
            DynamicPeakPlan::Append => {
                self.slots.entry(uid).or_default().insert(
                    key.to_owned(),
                    DynamicPeakSlot {
                        window_start_ms: now,
                        peak: bounded,
                    },
                );
            }
        }
    }

    #[cfg(test)]
    pub(super) fn backdate_window(&mut self, uid: u32, key: &str, delta_ms: u64) {
        if let Some(slot) = self.slots.get_mut(&uid).and_then(|m| m.get_mut(key)) {
            slot.window_start_ms = slot.window_start_ms.saturating_sub(delta_ms);
        }
    }
}
