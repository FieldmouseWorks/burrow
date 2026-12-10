//! [`parallel`](super::parallel) for `batch::bisect`'s rounds of output ranges: a batch of
//! several reserves under its size's learned peak and, refused admission or
//! stopped, goes back to be split rather than waiting or running whole again.
use super::parallel::{Pools, within_until_with};
use super::{Gauge, Side, Slot};
use crate::reserve::{self, Pool, eval_key, machine_pool};
use crate::{Result, err};
use std::ops::Range;
use std::time::Duration;

/// Like [`parallel`](super::parallel), for a `batch::bisect` round of output ranges: each
/// batch's result or failure, in order. A batch of several reserves under
/// its size's learned peak (`batch-<len>`, on `"apart"`'s reservations), is
/// stopped below `gauge.floor` even alone on an unshared host, and goes back
/// to `bisect` once stopped rather than running whole again. One a shared
/// machine has no room for while nothing holds a reservation fails at once,
/// for `bisect` to split, rather than waiting out [`reserve::max_wait`] for
/// room nothing would free; beside another it waits for that one to finish.
/// One alone (`apart`) waits, and is retried, as in [`parallel`](super::parallel).
pub fn parallel_batches<R: Send>(
    ranges: &[Range<usize>],
    side: &Side,
    f: impl Fn(&Range<usize>, &Slot) -> Result<R> + Sync,
) -> Result<Vec<Result<R>>> {
    let gauge = Gauge::machine();
    let pools = batch_pools(&machine_pool("apart"), eval_key, ranges);
    within_batches_with_pools(&gauge, &pools, ranges, side, reserve::max_wait(), f)
}
/// Each range's pool: `apart` for one alone, and for a batch of several its
/// size's learned peak on `apart`'s reservations, `key` keying a kind.
pub(super) fn batch_pools(
    apart: &Pool,
    key: impl Fn(&str) -> String,
    ranges: &[Range<usize>],
) -> Vec<Pool> {
    let pool = |n| apart.with_key(key(&format!("batch-{n}")));
    ranges
        .iter()
        .map(|r| {
            if r.len() > 1 {
                pool(r.len())
            } else {
                apart.clone()
            }
        })
        .collect()
}
pub(super) fn within_batches_with_pools<R: Send>(
    gauge: &Gauge,
    pools: &[Pool],
    ranges: &[Range<usize>],
    side: &Side,
    max_wait: Duration,
    f: impl Fn(&Range<usize>, &Slot) -> Result<R> + Sync,
) -> Result<Vec<Result<R>>> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    let split = |r: &Range<usize>| (r.len() > 1).then(|| format!("batch {r:?}"));
    let (mut ran, refused) = within_until_with(
        gauge,
        Pools::PerItem(pools),
        ranges,
        side,
        &stop,
        &|| true,
        max_wait,
        &split,
        f,
    )?;
    for (i, why) in refused {
        ran[i] = Some(Err(err(format!("{why}: split rather than waited for"))));
    }
    Ok(ran
        .into_iter()
        .map(|r| r.expect("unstoppable run produces or refuses every item"))
        .collect())
}
