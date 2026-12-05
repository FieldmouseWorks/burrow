//! Background settings watcher vacating active or re-adopted judge look and
//! build units on per-repo or global pause (zero wakeups / zero CPU when idle,
//! I4). Entries stay tracked and retry with bounded backoff until stopping the
//! underlying unit actually succeeds.

use crate::admission::repo_admitted;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const VACATE_POLL: Duration = Duration::from_millis(100);
const VACATE_RETRY_MAX: Duration = Duration::from_secs(5);

/// Callback invoked when pause vacating stops a registered unit. Must return
/// `Ok(())` only once the unit is confirmed stopped (or already inactive); an
/// `Err` keeps the unit registered for bounded-backoff retries without setting
/// `vacated` or `cancel`.
pub type VacateAction = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

struct TrackedUnit {
    generation: u64,
    repo: String,
    cancel: Arc<AtomicBool>,
    vacated: Arc<AtomicBool>,
    on_vacate: VacateAction,
    /// When `true`, retry `on_vacate` unconditionally (regardless of whether
    /// `repo` is currently paused) until it returns `Ok(())`. Used for
    /// rejected or failed-stop units so retries never stall when a repo is
    /// unpaused (e.g. usage holds, lowered caps, or post-run stop errors).
    force_stop: bool,
    backoff: Duration,
    next_retry: Option<Instant>,
}

struct DueUnit {
    key: String,
    generation: u64,
    repo: String,
    cancel: Arc<AtomicBool>,
    vacated: Arc<AtomicBool>,
    on_vacate: VacateAction,
    force_stop: bool,
}

struct WatcherState {
    shutdown: bool,
    next_generation: u64,
    units: BTreeMap<String, TrackedUnit>,
}

enum VacateOutcome {
    Stopped,
    Retry,
    Admitted,
}

fn collect_due(state: &WatcherState, now: Instant) -> Vec<DueUnit> {
    state
        .units
        .iter()
        .filter(|(_, u)| u.next_retry.is_none_or(|at| now >= at))
        .map(|(k, u)| DueUnit {
            key: k.clone(),
            generation: u.generation,
            repo: u.repo.clone(),
            cancel: Arc::clone(&u.cancel),
            vacated: Arc::clone(&u.vacated),
            on_vacate: Arc::clone(&u.on_vacate),
            force_stop: u.force_stop,
        })
        .collect()
}

fn check_due(
    settings: &burrow_settings::Config,
    due: Vec<DueUnit>,
) -> Vec<(String, u64, VacateOutcome)> {
    let mut outcomes = Vec::with_capacity(due.len());
    for unit in due {
        let outcome = if unit.force_stop || repo_admitted(settings, &unit.repo).is_err() {
            match (unit.on_vacate)() {
                Ok(()) => {
                    unit.vacated.store(true, Ordering::SeqCst);
                    unit.cancel.store(true, Ordering::SeqCst);
                    VacateOutcome::Stopped
                }
                Err(why) => {
                    eprintln!(
                        "burrow-judge: vacate stop failed for {} ({}): {why}; retrying",
                        unit.key, unit.repo
                    );
                    VacateOutcome::Retry
                }
            }
        } else {
            VacateOutcome::Admitted
        };
        outcomes.push((unit.key, unit.generation, outcome));
    }
    outcomes
}

fn apply_outcomes(state: &mut WatcherState, outcomes: Vec<(String, u64, VacateOutcome)>) {
    for (key, generation, outcome) in outcomes {
        match outcome {
            VacateOutcome::Stopped => {
                if state
                    .units
                    .get(&key)
                    .is_some_and(|e| e.generation == generation)
                {
                    state.units.remove(&key);
                }
            }
            VacateOutcome::Retry => {
                if let Some(entry) = state
                    .units
                    .get_mut(&key)
                    .filter(|e| e.generation == generation)
                {
                    let delay = entry.backoff;
                    entry.next_retry = Some(Instant::now() + delay);
                    entry.backoff = (delay * 2).min(VACATE_RETRY_MAX);
                }
            }
            VacateOutcome::Admitted => {
                if let Some(entry) = state
                    .units
                    .get_mut(&key)
                    .filter(|e| e.generation == generation)
                {
                    entry.next_retry = None;
                    entry.backoff = VACATE_POLL;
                }
            }
        }
    }
}

/// Watches live settings whenever at least one look or build unit is active
/// (sleeping on a condvar with zero wakeups when idle, I4) and vacates any
/// unit whose repository is paused or whose layer is lowered, retrying with
/// bounded backoff until `on_vacate` confirms the unit stopped.
pub struct VacateWatcher {
    shared: Arc<(Mutex<WatcherState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl VacateWatcher {
    pub fn start(settings: burrow_settings::Config) -> Self {
        let shared = Arc::new((
            Mutex::new(WatcherState {
                shutdown: false,
                next_generation: 0,
                units: BTreeMap::new(),
            }),
            Condvar::new(),
        ));
        let bg = Arc::clone(&shared);
        let thread = thread::spawn(move || {
            let mut state = bg.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                if state.units.is_empty() {
                    state = bg.1.wait(state).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let due = collect_due(&state, Instant::now());
                drop(state);

                let outcomes = check_due(&settings, due);

                state = bg.0.lock().unwrap_or_else(|e| e.into_inner());
                apply_outcomes(&mut state, outcomes);
                if state.shutdown {
                    return;
                }
                if state.units.is_empty() {
                    continue;
                }
                let (next, _) =
                    bg.1.wait_timeout(state, VACATE_POLL)
                        .unwrap_or_else(|e| e.into_inner());
                state = next;
            }
        });
        Self {
            shared,
            thread: Some(thread),
        }
    }

    /// Register (or atomically replace) a live unit for pause vacating.
    pub fn register(
        &self,
        key: String,
        repo: String,
        cancel: Arc<AtomicBool>,
        vacated: Arc<AtomicBool>,
        on_vacate: VacateAction,
    ) {
        let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        let generation = state.next_generation;
        state.next_generation += 1;
        state.units.insert(
            key,
            TrackedUnit {
                generation,
                repo,
                cancel,
                vacated,
                on_vacate,
                force_stop: false,
                backoff: VACATE_POLL,
                next_retry: None,
            },
        );
        self.shared.1.notify_all();
    }

    /// Register a rejected or failed-stop unit for unconditional background
    /// stop retries with bounded exponential backoff until `on_stop` returns
    /// `Ok(())`.
    pub fn register_stop_retry(&self, key: String, repo: String, on_stop: VacateAction) {
        let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        let generation = state.next_generation;
        state.next_generation += 1;
        state.units.insert(
            key,
            TrackedUnit {
                generation,
                repo,
                cancel: Arc::new(AtomicBool::new(false)),
                vacated: Arc::new(AtomicBool::new(false)),
                on_vacate: on_stop,
                force_stop: true,
                backoff: VACATE_POLL,
                next_retry: Some(Instant::now() + VACATE_POLL),
            },
        );
        self.shared.1.notify_all();
    }

    /// Atomically replace the callback of an active tracked unit (preserving
    /// its retry schedule) and mark it for unconditional stop retries. Returns
    /// `true` if `key` was still tracked, or `false` if it had already been
    /// stopped and removed.
    pub fn replace_retry_action(&self, key: &str, new_action: VacateAction) -> bool {
        let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = state.units.get_mut(key) else {
            return false;
        };
        entry.on_vacate = new_action;
        entry.force_stop = true;
        true
    }

    /// Remove a unit from pause watching once it is confirmed stopped or drained.
    pub fn unregister(&self, key: &str) {
        let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        state.units.remove(key);
    }

    /// Whether `key` is currently tracked by the pause watcher.
    pub fn is_tracked(&self, key: &str) -> bool {
        self.shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .units
            .contains_key(key)
    }
}

impl Drop for VacateWatcher {
    fn drop(&mut self) {
        {
            let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            self.shared.1.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}
