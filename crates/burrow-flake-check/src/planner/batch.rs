//! Evaluations of several at once. Evaluated apart, each output (or each
//! check the negative asks about) starts a nix of its own that copies the
//! flake's source and evaluates its inputs again before it gets to the one
//! thing it was asked; in a batch, one nix does that once for all of them.
//!
//! A batch that fails as a whole (one of its outputs throws, it's killed,
//! the watch stops it for memory, or its answer can't be read) is split in
//! two, and each half evaluated again in the next round, until one that
//! fails is alone: that one keeps its own error, as it had evaluated apart,
//! and every other gets its answer from a batch that evaluated. One that
//! runs out of its heap ([`HEAP`]) is evaluated apart at once instead.
use super::*;
use crate::builds::flags::parse_u32_pos;
use crate::reserve::RESERVE;
use std::fmt;
use std::ops::Range;

/// How many evaluations one nix takes at most, unless `BURROW_EVAL_BATCH`
/// says otherwise (1 evaluates each apart). Four of burrow's NixOS checks
/// took 2.4 times less in one nix than apart, eight of its packages 7 times
/// less; but nix keeps every output a batch has evaluated until it's done,
/// so what a batch holds grows with each, hence [`HEAP`], and the fewer in
/// a batch that runs out of it, the less is lost.
pub(crate) const BATCH: usize = 4;

/// The most heap one nix evaluating several may take: what `memory.rs`
/// admits one evaluation for ([`RESERVE`]), so a batch holds about what one
/// output apart was assumed to (its heap, and some 600M besides). Without
/// it a batch of NixOS tests grows past the job's memory, and alone (as the
/// first of a flake is, to learn its peak) nothing stops it; a 16 GiB
/// runner went down evaluating burrow's checks 8 at a time. One output
/// alone has no cap, as before batches.
pub(crate) const HEAP: i128 = RESERVE;

/// Caps `c`'s heap at [`HEAP`] when it evaluates more than one thing
/// (Boehm GC's `GC_MAXIMUM_HEAP_SIZE`, which nix's evaluator runs on).
pub(crate) fn capped(c: &mut Command, n: usize) {
    if n > 1 {
        c.env("GC_MAXIMUM_HEAP_SIZE", HEAP.to_string());
    }
}

/// A batch that ran out of [`HEAP`]. Its outputs are evaluated apart, not
/// halved: some of burrow's NixOS tests hold more than [`HEAP`] alone, and
/// each half could run out again, losing what it had evaluated each time.
#[derive(Debug)]
pub(crate) struct OutOfHeap(pub(crate) String);

impl fmt::Display for OutOfHeap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OutOfHeap {}

/// Whether nix said it ran out of memory: what it says when it runs past
/// [`HEAP`], in plain text or in `--log-format internal-json`.
pub(crate) fn out_of_heap(stderr: &str) -> bool {
    stderr.contains("out of memory")
}

/// The most evaluations one nix takes: `BURROW_EVAL_BATCH`, or [`BATCH`].
pub(crate) fn size() -> Result<usize> {
    let raw = var("BURROW_EVAL_BATCH");
    if raw.trim().is_empty() {
        return Ok(BATCH);
    }
    Ok(usize::try_from(parse_u32_pos(&raw, "BURROW_EVAL_BATCH")?).unwrap_or(usize::MAX))
}

/// `range` in runs of at most `size`, in order.
pub(crate) fn chunks(range: Range<usize>, size: usize) -> Vec<Range<usize>> {
    let size = size.max(1);
    range
        .clone()
        .step_by(size)
        .map(|start| start..(start + size).min(range.end))
        .collect()
}

/// What a round gave each of its batches: every item's result in order, or
/// the batch's failure.
pub(crate) type Round<R> = Result<Vec<Result<Vec<R>>>>;

/// Each of `n` items' result, from `batches` (runs that cover `0..n` once
/// each) evaluated a round at a time: `round` evaluates each batch it's
/// given, side by side if it likes, and gives each batch's results or its
/// failure. A batch of more than one that failed, or that gave other than
/// one result an item, is split in two halves for the next round, or into
/// each item alone if it ran out of its heap ([`OutOfHeap`]); one alone
/// keeps its failure as its item's result. `round` failing as a whole fails
/// it all.
pub(crate) fn bisect<R>(
    n: usize,
    batches: Vec<Range<usize>>,
    mut round: impl FnMut(&[Range<usize>]) -> Round<R>,
) -> Result<Vec<Result<R>>> {
    let mut results: Vec<Option<Result<R>>> = (0..n).map(|_| None).collect();
    let mut pending = batches;
    while !pending.is_empty() {
        let got = round(&pending)?;
        if got.len() != pending.len() {
            return Err(err(format!(
                "{} batches gave {} answers",
                pending.len(),
                got.len()
            )));
        }
        let mut next = Vec::new();
        for (range, res) in pending.iter().zip(got) {
            let res = res.and_then(|each| {
                if each.len() == range.len() {
                    Ok(each)
                } else {
                    Err(err(format!(
                        "{} evaluations gave {} answers",
                        range.len(),
                        each.len()
                    )))
                }
            });
            match res {
                Ok(each) => {
                    for (i, r) in range.clone().zip(each) {
                        results[i] = Some(Ok(r));
                    }
                }
                Err(e) if range.len() == 1 => results[range.start] = Some(Err(e)),
                Err(e) if e.is::<OutOfHeap>() => next.extend(range.clone().map(|i| i..i + 1)),
                Err(_) => {
                    let mid = range.start + range.len() / 2;
                    next.push(range.start..mid);
                    next.push(mid..range.end);
                }
            }
        }
        pending = next;
    }
    results
        .into_iter()
        .enumerate()
        .map(|(i, r)| r.ok_or_else(|| err(format!("no batch evaluated item {i}"))))
        .collect()
}

/// Each of `n` shares of `total`, as even as whole numbers let them be, and
/// adding up to it: what each output of a batch took, as far as one nix
/// for all of them can say.
pub(crate) fn shares(total: u64, n: usize) -> Vec<u64> {
    let Ok(count) = u64::try_from(n) else {
        return vec![0; n];
    };
    if count == 0 {
        return Vec::new();
    }
    let (each, left) = (total / count, total % count);
    (0..count).map(|k| each + u64::from(k < left)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Each item's answer or error, and each round's batches.
    type Ran = (
        Vec<std::result::Result<usize, String>>,
        Vec<Vec<Range<usize>>>,
    );

    /// A round that evaluates each batch in one go, failing any that holds
    /// one of `bad`, and keeps the batches it was given.
    fn run(n: usize, size: usize, bad: &[usize]) -> Ran {
        let rounds = RefCell::new(Vec::new());
        let got = bisect(n, chunks(0..n, size), |batches| {
            rounds.borrow_mut().push(batches.to_vec());
            Ok(batches
                .iter()
                .map(|r| match r.clone().find(|i| bad.contains(i)) {
                    Some(i) => Err(err(format!("item {i} throws"))),
                    None => Ok(r.clone().map(|i| i * 10).collect()),
                })
                .collect())
        })
        .unwrap();
        let got = got
            .into_iter()
            .map(|r| r.map_err(|e| e.to_string()))
            .collect();
        (got, rounds.into_inner())
    }

    #[test]
    fn chunks_cover_the_range_once_in_order() {
        assert_eq!(chunks(0..10, 4), [0..4, 4..8, 8..10]);
        assert_eq!(chunks(3..5, 8), vec![3..5; 1]);
        assert_eq!(chunks(2..5, 1), [2..3, 3..4, 4..5]);
        assert_eq!(chunks(0..3, 0), [0..1, 1..2, 2..3]);
        assert!(chunks(4..4, 8).is_empty());
    }

    /// 20 outputs, 8 a batch: three nix processes instead of twenty.
    #[test]
    fn every_item_in_few_evaluations() {
        let (got, rounds) = run(20, 8, &[]);
        assert_eq!(got, (0..20).map(|i| Ok(i * 10)).collect::<Vec<_>>());
        assert_eq!(rounds, [vec![0..8, 8..16, 16..20]]);
    }

    /// A batch with one that throws is halved until that one is alone, and
    /// it alone keeps an error; the rest of its batch still evaluates.
    #[test]
    fn a_failure_is_bisected_down_to_its_own() {
        let (got, rounds) = run(16, 8, &[5]);
        for (i, r) in got.iter().enumerate() {
            if i == 5 {
                assert_eq!(r, &Err("item 5 throws".to_owned()), "{got:?}");
            } else {
                assert_eq!(r, &Ok(i * 10), "{i}: {got:?}");
            }
        }
        assert_eq!(
            rounds,
            [
                vec![0..8, 8..16],
                vec![0..4, 4..8],
                vec![4..6, 6..8],
                vec![4..5, 5..6],
            ]
        );
        let evaluations: usize = rounds.iter().map(Vec::len).sum();
        assert!(
            evaluations < 16,
            "{evaluations} nix processes for 16 outputs"
        );
    }

    #[test]
    fn several_failures_each_keep_their_own() {
        let (got, _) = run(9, 4, &[0, 3, 8]);
        for (i, r) in got.iter().enumerate() {
            if [0, 3, 8].contains(&i) {
                assert_eq!(r, &Err(format!("item {i} throws")), "{got:?}");
            } else {
                assert_eq!(r, &Ok(i * 10), "{i}: {got:?}");
            }
        }
    }

    /// A batch that ran out of its heap is evaluated each alone, not
    /// halved: a half of heavy ones would run out again.
    #[test]
    fn one_out_of_its_heap_is_evaluated_apart() {
        let rounds = RefCell::new(Vec::new());
        let got = bisect(6, chunks(0..6, 4), |batches| {
            rounds.borrow_mut().push(batches.to_vec());
            Ok(batches
                .iter()
                .map(|r| {
                    if r.len() > 2 {
                        Err(Box::new(OutOfHeap("out of memory".into())) as _)
                    } else {
                        Ok(r.clone().collect())
                    }
                })
                .collect())
        })
        .unwrap();
        assert_eq!(
            got.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4, 5]
        );
        assert_eq!(
            rounds.into_inner(),
            [vec![0..4, 4..6], vec![0..1, 1..2, 2..3, 3..4]]
        );
        assert!(out_of_heap("error: out of memory\n"));
        assert!(out_of_heap(
            r#"@nix {"action":"msg","level":0,"msg":"\u001b[31;1merror:\u001b[0m out of memory"}"#
        ));
        assert!(!out_of_heap("error: attribute 'x' missing"));
    }

    /// A batch that gives too few answers is split like a failed one, and
    /// a round that fails as a whole fails it all.
    #[test]
    fn a_short_answer_splits_and_a_failed_round_fails() {
        let got = bisect(4, chunks(0..4, 4), |batches| {
            Ok(batches
                .iter()
                .map(|r| {
                    if r.len() > 1 {
                        Ok(vec![0; r.len() - 1])
                    } else {
                        Ok(vec![r.start])
                    }
                })
                .collect())
        })
        .unwrap();
        assert_eq!(
            got.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
        let e = bisect::<usize>(4, chunks(0..4, 2), |_| Err(err("no room")))
            .unwrap_err()
            .to_string();
        assert_eq!(e, "no room");
    }

    /// A batch's heap is capped at what one evaluation is admitted for; one
    /// output alone isn't capped.
    #[test]
    fn only_a_batch_is_capped() {
        let heap = |n| {
            let mut c = cmd("nix", &["eval"]);
            capped(&mut c, n);
            c.get_envs()
                .find(|(k, _)| *k == "GC_MAXIMUM_HEAP_SIZE")
                .and_then(|(_, v)| v)
                .map(|v| v.to_string_lossy().into_owned())
        };
        assert_eq!(heap(1), None);
        assert_eq!(heap(2), Some((4_i128 << 30).to_string()));
        assert_eq!(heap(8), Some(RESERVE.to_string()));
    }

    #[test]
    fn shares_add_up_to_the_whole() {
        assert_eq!(shares(10, 4), [3, 3, 2, 2]);
        assert_eq!(shares(7, 1), [7]);
        assert_eq!(shares(2, 3), [1, 1, 0]);
        assert!(shares(5, 0).is_empty());
        assert_eq!(shares(1000, 8).iter().sum::<u64>(), 1000);
    }
}
