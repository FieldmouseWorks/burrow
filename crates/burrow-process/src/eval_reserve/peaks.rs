//! Learned evaluation memory peaks and per-UID dynamic coalescing.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

/// Recent peak samples kept per evaluation key.
pub(super) const PEAK_WINDOW: usize = 16;
/// Prefix of anonymous work-tree evaluation keys derived from `cwd`.
pub(super) const TREE_KEY_PREFIX: &str = "tree:";
/// Distinct evaluation keys a single dynamic UID may introduce per coalescing window.
pub(super) const MAX_PEAK_KEYS_PER_DYNAMIC_UID: usize = 12;
/// Coalescing window for dynamic-UID peak updates on the same key (10 minutes).
pub(super) const DYNAMIC_PEAK_COALESCE_MS: u64 = 10 * 60 * 1000;
/// Most evaluation keys `peaks.json` keeps learned.
pub(super) const MAX_PEAK_KEYS: usize = 256;
/// Most of those that may be one work tree's own (`tree:` keys without a repository name).
pub(super) const MAX_TREE_PEAK_KEYS: usize = 64;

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

    /// Learns `peak` for `key` as [`Self::record`] does, first evicting
    /// what the table's bounds say must go for a new key: [`MAX_PEAK_KEYS`]
    /// in all, and no more than [`MAX_TREE_PEAK_KEYS`] of them `tree:` keys.
    /// `tree:` keys only ever displace each other, oldest first; a persistent
    /// key displaces the oldest `tree:` key first, and the oldest persistent
    /// one only when persistent keys alone fill the table. `may_evict` false
    /// learns only what needs no eviction. Nothing changes when it errs.
    pub(super) fn learn(
        &mut self,
        key: &str,
        peak: i128,
        floor: i128,
        now: u64,
        may_evict: bool,
    ) -> Result<(), &'static str> {
        let evict = self.evictions_for(key)?;
        if !evict.is_empty() && !may_evict {
            return Err("dynamic user cannot evict existing evaluation peak keys");
        }
        for old in &evict {
            self.peaks.remove(old);
        }
        self.record(key, peak, floor, now);
        Ok(())
    }

    /// The keys to evict, oldest first, before `key` may be learned.
    fn evictions_for(&self, key: &str) -> Result<Vec<String>, &'static str> {
        if self.peaks.contains_key(key) {
            return Ok(Vec::new());
        }
        let oldest_first = |tree: bool| {
            let mut keys: Vec<(&String, u64)> = self
                .peaks
                .iter()
                .filter(|(k, _)| is_tree_key(k) == tree)
                .map(|(k, e)| (k, e.updated_ms))
                .collect();
            keys.sort_by_key(|&(k, at)| (at, k));
            keys.into_iter().map(|(k, _)| k.clone())
        };
        let trees = oldest_first(true).collect::<Vec<_>>();
        let over_total = (self.peaks.len() + 1).saturating_sub(MAX_PEAK_KEYS);
        if is_tree_key(key) {
            let over_trees = (trees.len() + 1).saturating_sub(MAX_TREE_PEAK_KEYS);
            let need = over_total.max(over_trees);
            if need > trees.len() {
                return Err(
                    "persistent evaluation peak keys fill the table; a tree: key never displaces one",
                );
            }
            return Ok(trees.into_iter().take(need).collect());
        }
        Ok(trees
            .into_iter()
            .chain(oldest_first(false))
            .take(over_total)
            .collect())
    }
}

/// Whether `key` is an anonymous work-tree key (`tree:...`).
pub(super) fn is_tree_key(key: &str) -> bool {
    key.starts_with(TREE_KEY_PREFIX)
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

#[cfg(test)]
mod tests {
    use super::*;

    const FLOOR: i128 = 2 << 30;
    const G: i128 = 1 << 30;

    fn tree_count(peaks: &PeakFile) -> usize {
        peaks.peaks.keys().filter(|k| is_tree_key(k)).count()
    }

    #[test]
    fn tree_keys_cap_at_limit_and_never_evict_persistent_keys() {
        let mut peaks = PeakFile::default();
        let persistent = [
            "proof:acme/widget:agents",
            "repo:FieldmouseWorks/remi:apart",
            "repo:FieldmouseWorks/remi:whole",
            "update-vm-test:checks.x86_64-linux.agents",
        ];
        for (idx, key) in persistent.iter().enumerate() {
            peaks.learn(key, 6 * G, FLOOR, idx as u64, true).unwrap();
        }
        for i in 0..(MAX_PEAK_KEYS + 44) {
            let key = format!("{TREE_KEY_PREFIX}{i:016x}:batch-8");
            peaks
                .learn(&key, 5 * G, FLOOR, (100 + i) as u64, true)
                .unwrap();
        }
        for key in persistent {
            assert_eq!(peaks.expected(key, FLOOR), Some(6 * G), "{key}");
        }
        assert_eq!(tree_count(&peaks), MAX_TREE_PEAK_KEYS);
        assert!(peaks.peaks.contains_key(&format!(
            "{TREE_KEY_PREFIX}{:016x}:batch-8",
            MAX_PEAK_KEYS + 43
        )));
        assert!(
            !peaks
                .peaks
                .contains_key(&format!("{TREE_KEY_PREFIX}0000000000000000:batch-8"))
        );
    }

    #[test]
    fn persistent_key_displaces_tree_key_before_persistent_one() {
        let mut peaks = PeakFile::default();
        for i in 0..(MAX_PEAK_KEYS - 4) {
            let key = format!("repo:org/r{i}:apart");
            peaks.learn(&key, 5 * G, FLOOR, i as u64, true).unwrap();
        }
        for i in 0..4 {
            let key = format!("{TREE_KEY_PREFIX}{i:016x}:apart");
            peaks
                .learn(&key, 5 * G, FLOOR, (1000 + i) as u64, true)
                .unwrap();
        }
        assert_eq!(peaks.peaks.len(), MAX_PEAK_KEYS);
        peaks
            .learn("repo:org/new:apart", 6 * G, FLOOR, 2000, true)
            .unwrap();
        assert_eq!(peaks.peaks.len(), MAX_PEAK_KEYS);
        assert!(peaks.peaks.contains_key("repo:org/r0:apart"));
        assert!(
            !peaks
                .peaks
                .contains_key(&format!("{TREE_KEY_PREFIX}0000000000000000:apart"))
        );
        assert!(peaks.peaks.contains_key("repo:org/new:apart"));
    }

    #[test]
    fn dynamic_user_cannot_evict_and_tree_key_fails_when_persistent_fills_table() {
        let mut peaks = PeakFile::default();
        for i in 0..MAX_PEAK_KEYS {
            let key = format!("repo:org/p{i}:apart");
            peaks.learn(&key, 5 * G, FLOOR, i as u64, true).unwrap();
        }
        let err_dyn = peaks
            .learn("repo:org/extra:apart", 6 * G, FLOOR, 9999, false)
            .unwrap_err();
        assert!(err_dyn.contains("dynamic user"), "{err_dyn}");
        let err_tree = peaks
            .learn(
                &format!("{TREE_KEY_PREFIX}deadbeefdeadbeef:apart"),
                6 * G,
                FLOOR,
                9999,
                true,
            )
            .unwrap_err();
        assert!(err_tree.contains("tree: key"), "{err_tree}");
        assert_eq!(peaks.peaks.len(), MAX_PEAK_KEYS);
    }
}
