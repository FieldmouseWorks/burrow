//! Every check's derivation in one evaluation a tree (#1687). Evaluated
//! apart, each check imports the flake and its inputs again, and the
//! negative's two trees took an hour of evaluations on a hosted runner,
//! almost all of it on checks whose derivation the new tests don't change.
//! One evaluation shares that work, and gives the same derivations, so what
//! the run compares, builds and finds is what it was.
//!
//! What it can't give goes the way it always went, evaluated apart:
//! - a check whose own evaluation throws or fails an assertion
//!   (`builtins.tryEval` catches those inside the one evaluation), or that
//!   the tree hasn't got: that check alone;
//! - an evaluation that fails as a whole (an error `tryEval` can't catch,
//!   such as an abort, a missing attribute or a type error; a kill, a limit,
//!   running out of memory, or memory admission / watch in [`memory::guarded`]),
//!   or whose answer can't be read: every check.
use super::*;
use std::time::{Duration, Instant};
/// The Nix function that gives each of `names`' derivation in `system`'s
/// checks, in order, or null where it has none to give.
fn apply(system: &str, names: &[String]) -> String {
    let list: Vec<_> = names.iter().map(|n| nix_string(n)).collect();
    format!(
        "o: let cs = o.checks.{system} or {{ }}; \
         drv = n: if cs ? ${{n}} then (let r = builtins.tryEval cs.${{n}}.drvPath; in if r.success then r.value else null) else null; \
         in map drv [ {} ]",
        list.join(" ")
    )
}
/// What the one evaluation printed, as each check's derivation: None for
/// all of them if it isn't a list of one string or null for each.
fn read(stdout: &[u8], names: usize) -> Option<Vec<Option<String>>> {
    let got: Vec<Option<String>> = serde_json::from_slice(stdout).ok()?;
    (got.len() == names).then_some(got)
}
const WHOLE_BATCH: usize = 16;
/// Initial bulk batch size on machines with at most 16 GiB effective memory
/// (such as hosted 16 GiB runners), avoiding repeated 16-check OOM kills
/// before splitting down to 8 (#1685).
const SMALL_WHOLE_BATCH: usize = 8;
const SMALL_MEM_CAP: i128 = 16 << 30;
/// Smallest batch size eligible to split in half after a memory-pressure stop
/// or reserve refusal: every resulting sub-batch evaluates at least 2 checks,
/// while smaller chunks fall back directly to per-check evaluation (`apart`)
/// or abort remaining bulk batches on reserve refusal.
const MIN_SPLIT_BATCH: usize = 4;
/// Brief pause after a memory-pressure kill so kernel page reclaim settles
/// before starting the smaller retry batch.
const OOM_RECLAIM_PAUSE: Duration = Duration::from_secs(2);

fn initial_batch_size(capacity: Option<i128>) -> usize {
    match capacity {
        Some(cap) if cap > SMALL_MEM_CAP => WHOLE_BATCH,
        _ => SMALL_WHOLE_BATCH,
    }
}

/// Per-batch-size reservation peak key (`whole-16`, `whole-8`, `whole-4`,
/// `whole-2`) so a high peak from a larger batch never blocks smaller split
/// batches from admission.
fn batch_peak_key(len: usize) -> &'static str {
    match len {
        0..=2 => "whole-2",
        3..=4 => "whole-4",
        5..=8 => "whole-8",
        _ => "whole-16",
    }
}

fn is_memory_stop(msg: &str) -> bool {
    msg.contains("ran short of memory")
}

fn is_fatal_admission_abort(msg: &str) -> bool {
    msg.contains("memory limit is unknown") || msg.contains("reservation state unavailable")
}

fn is_reserve_refusal(msg: &str) -> bool {
    msg.contains("reserve") && !is_fatal_admission_abort(msg)
}

fn print_batch_fallback(total: usize, idx: usize, at: &str, count: usize, why: &str) {
    if total == 1 {
        println!("the checks didn't evaluate in one go in {at} ({why}): evaluating each apart");
    } else {
        println!(
            "batch {}/{total} didn't evaluate in one go in {at} ({why}): evaluating its {count} checks apart",
            idx + 1
        );
    }
}

fn print_batch_split(total: usize, idx: usize, at: &str, left: usize, right: usize, why: &str) {
    let count = left + right;
    if total == 1 {
        println!("the checks {why} in {at} ({count} checks): splitting into {left} + {right}");
    } else {
        println!(
            "batch {}/{total} {why} in {at} ({count} checks): splitting into {left} + {right}",
            idx + 1
        );
    }
}

/// How a tree's checks were evaluated, in their order, run by run. Only
/// how, never what any gave: the negative tree's checks weigh what the
/// base's do, so it's evaluated as the base's were, and runs short of
/// memory where the base didn't, if anywhere, rather than again where the
/// base did (#1730).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Part {
    /// So many evaluated in one go.
    Whole(usize),
    /// So many evaluated apart: the batch failed, or ran short of memory
    /// at its smallest.
    Apart(usize),
    /// So many not yet tried in one go, in batches of [`WHOLE_BATCH`].
    Untried(usize),
}

impl Part {
    fn len(&self) -> usize {
        let (Part::Whole(n) | Part::Apart(n) | Part::Untried(n)) = *self;
        n
    }
}

/// Each of `names`' derivation in the base, then in the negative tree, from
/// evaluations in one go (`eval(tree, checks, label)`): in batches of at
/// most `initial_batch` checks (8 on <=16G machines, 16 above) so a single
/// `nix eval` never accumulates all checks' NixOS evaluations before
/// finishing, adapting downward after an OOM or reserve split and
/// binary-splitting down to [`MIN_SPLIT_BATCH`] before falling back to
/// `None` (evaluated apart). The negative tree is evaluated in the runs the
/// base's took ([`Part`]), and not at all in one go if none of the base's
/// went. A base `kept` from an earlier run (`base_drvs.rs`) isn't evaluated
/// at all: nothing says where its batches ran short, so the negative tree
/// is tried from `initial_batch`, as the base would have been, the
/// machine's learned peaks for each batch size steering its admission.
fn whole_trees_with(
    names: &[String],
    initial_batch: usize,
    mut on_oom_reclaim: impl FnMut(),
    kept: Option<Vec<Option<String>>>,
    mut eval: impl FnMut(&str, &[String], &str) -> Result<Output>,
) -> [Vec<Option<String>>; 2] {
    let untried = [Part::Untried(names.len())];
    if let Some(base) = kept.filter(|b| b.len() == names.len()) {
        let (negative, ..) = eval_chunks_with(
            names,
            &untried,
            initial_batch,
            "negative",
            &mut on_oom_reclaim,
            |c, l| eval("negative", c, l),
        );
        return [base, negative];
    }
    let (base, base_ok, shape, adapted_batch) = eval_chunks_with(
        names,
        &untried,
        initial_batch,
        "base",
        &mut on_oom_reclaim,
        |c, l| eval("base", c, l),
    );
    let negative = if base_ok {
        eval_chunks_with(
            names,
            &shape,
            adapted_batch,
            "negative",
            &mut on_oom_reclaim,
            |c, l| eval("negative", c, l),
        )
        .0
    } else {
        vec![None; names.len()]
    };
    [base, negative]
}

/// `checks`' derivations in `tree`, in one evaluation under
/// [`memory::guarded_with_key`] using the batch-size peak key.
fn eval_whole(system: &str, tree: &Path, checks: &[String], label: &str) -> Result<Output> {
    let mut c = evaluator::nix_eval(&[
        "--no-update-lock-file",
        "--option",
        "eval-cache",
        "false",
        "--log-format",
        "internal-json",
        "--json",
    ]);
    c.args([&format!("{}#.", s(tree)), "--apply", &apply(system, checks)]);
    memory::guarded_with_key(c, label, batch_peak_key(checks.len()))
}

enum ChunkOutcome {
    Continue,
    AbortAll,
}

/// What a tree's evaluations gave so far: each check's derivation (`None`
/// to evaluate apart), how each run of them was evaluated, and whether any
/// was in one go.
#[derive(Default)]
struct Got {
    drvs: Vec<Option<String>>,
    shape: Vec<Part>,
    any_bulk_ok: bool,
}

impl Got {
    fn whole(&mut self, drvs: Vec<Option<String>>) {
        self.any_bulk_ok = true;
        self.shape.push(Part::Whole(drvs.len()));
        self.drvs.extend(drvs);
    }
    fn left(&mut self, part: Part) {
        self.drvs.extend(std::iter::repeat_n(None, part.len()));
        if let (Some(Part::Untried(prev)), Part::Untried(n)) = (self.shape.last_mut(), &part) {
            *prev += n;
        } else {
            self.shape.push(part);
        }
    }
}

struct ChunkRunner<'a, R, E> {
    at: &'a str,
    batch_cap: usize,
    got: Got,
    on_oom_reclaim: &'a mut R,
    eval: E,
}

impl<R, E> ChunkRunner<'_, R, E>
where
    R: FnMut(),
    E: FnMut(&[String], &str) -> Result<Output>,
{
    fn split_chunk(&mut self, chunk: &[String], pos: (usize, usize), why: &str) -> ChunkOutcome {
        let mid = chunk.len() / 2;
        self.batch_cap = self.batch_cap.min(mid.max(MIN_SPLIT_BATCH / 2));
        print_batch_split(pos.0, pos.1, self.at, mid, chunk.len() - mid, why);
        if matches!(self.eval_chunk(&chunk[..mid], pos), ChunkOutcome::AbortAll) {
            return ChunkOutcome::AbortAll;
        }
        self.eval_chunk(&chunk[mid..], pos)
    }

    fn eval_chunk(&mut self, chunk: &[String], (total, idx): (usize, usize)) -> ChunkOutcome {
        let label = if total == 1 {
            format!("all {} checks' evaluation in {}", chunk.len(), self.at)
        } else {
            format!(
                "batch {}/{total} ({} checks) evaluation in {}",
                idx + 1,
                chunk.len(),
                self.at
            )
        };
        match (self.eval)(chunk, &label) {
            Ok(o) if o.status.success() => {
                if let Some(drvs) = read(&o.stdout, chunk.len()) {
                    self.got.whole(drvs);
                    return ChunkOutcome::Continue;
                }
                print_batch_fallback(total, idx, self.at, chunk.len(), &o.status.to_string());
                self.got.left(Part::Apart(chunk.len()));
                ChunkOutcome::Continue
            }
            Ok(o) => {
                print_batch_fallback(total, idx, self.at, chunk.len(), &o.status.to_string());
                classify::errors(&o.stderr);
                self.got.left(Part::Apart(chunk.len()));
                ChunkOutcome::Continue
            }
            Err(e) => {
                let msg = e.to_string();
                if is_fatal_admission_abort(&msg) {
                    print_batch_fallback(total, idx, self.at, chunk.len(), &msg);
                    self.got.left(Part::Untried(chunk.len()));
                    return ChunkOutcome::AbortAll;
                }
                if is_reserve_refusal(&msg) {
                    if chunk.len() >= MIN_SPLIT_BATCH {
                        return self.split_chunk(chunk, (total, idx), &msg);
                    }
                    print_batch_fallback(total, idx, self.at, chunk.len(), &msg);
                    self.got.left(Part::Untried(chunk.len()));
                    return ChunkOutcome::AbortAll;
                }
                if is_memory_stop(&msg) {
                    (self.on_oom_reclaim)();
                    if chunk.len() >= MIN_SPLIT_BATCH {
                        return self.split_chunk(chunk, (total, idx), "ran short of memory");
                    }
                }
                print_batch_fallback(total, idx, self.at, chunk.len(), &msg);
                self.got.left(Part::Apart(chunk.len()));
                ChunkOutcome::Continue
            }
        }
    }
}

fn remaining_whole_runs(plan: &[Part], untried_left: usize, batch_size: usize) -> usize {
    let b = batch_size.max(1);
    let mut n = untried_left.div_ceil(b);
    for part in plan {
        match *part {
            Part::Whole(_) => n += 1,
            Part::Apart(_) => {}
            Part::Untried(m) => n += m.div_ceil(b),
        }
    }
    n
}

fn eval_chunks_with(
    names: &[String],
    plan: &[Part],
    batch_size: usize,
    at: &str,
    on_oom_reclaim: &mut impl FnMut(),
    eval: impl FnMut(&[String], &str) -> Result<Output>,
) -> (Vec<Option<String>>, bool, Vec<Part>, usize) {
    if names.is_empty() {
        return (Vec::new(), true, Vec::new(), batch_size.max(1));
    }
    let started = Instant::now();
    // The plan's runs, each in one go (`true`) or apart; what it hasn't
    // tried, in batches sized by `runner.batch_cap` (which adapts downward on
    // memory stops or reserve splits). One that isn't of these names is none.
    let untried = [Part::Untried(names.len())];
    let plan = if plan.iter().map(Part::len).sum::<usize>() == names.len() {
        plan
    } else {
        &untried
    };
    let mut runner = ChunkRunner {
        at,
        batch_cap: batch_size.max(1),
        got: Got::default(),
        on_oom_reclaim,
        eval,
    };
    let mut idx = 0;
    let mut aborted = false;
    for (pi, part) in plan.iter().enumerate() {
        let tail = &plan[pi + 1..];
        match *part {
            Part::Apart(n) => runner.got.left(Part::Apart(n)),
            Part::Whole(n) => {
                let from = runner.got.drvs.len();
                let chunk = &names[from..from + n];
                let total = idx + 1 + remaining_whole_runs(tail, 0, runner.batch_cap);
                let outcome = runner.eval_chunk(chunk, (total, idx));
                idx += 1;
                if matches!(outcome, ChunkOutcome::AbortAll) {
                    aborted = true;
                    break;
                }
            }
            Part::Untried(mut left) => {
                while left > 0 {
                    let from = runner.got.drvs.len();
                    let k = left.min(runner.batch_cap.max(1));
                    let chunk = &names[from..from + k];
                    left -= k;
                    let total = idx + 1 + remaining_whole_runs(tail, left, runner.batch_cap);
                    let outcome = runner.eval_chunk(chunk, (total, idx));
                    idx += 1;
                    if matches!(outcome, ChunkOutcome::AbortAll) {
                        aborted = true;
                        break;
                    }
                }
                if aborted {
                    break;
                }
            }
        }
    }
    if aborted {
        let rest = names.len() - runner.got.drvs.len();
        if rest > 0 {
            runner.got.left(Part::Untried(rest));
        }
    }
    let ChunkRunner { got, batch_cap, .. } = runner;
    if got.any_bulk_ok {
        let apart = got.drvs.iter().filter(|d| d.is_none()).count();
        println!(
            "{} of {} checks evaluated in one go in {at}, in {}s{}",
            names.len() - apart,
            names.len(),
            started.elapsed().as_secs(),
            if apart == 0 {
                String::new()
            } else {
                format!(": the other {apart} apart")
            }
        );
    }
    (got.drvs, got.any_bulk_ok, got.shape, batch_cap)
}
/// Every check's evaluation on the base, then every check's on the
/// negative tree, as the run compares them: each tree in one evaluation,
/// one after the other, the negative's in the runs the base's took
/// ([`Part`]); what that can't give, apart as before, side by side (a
/// check's two weigh the same, so side by side a big one would be twice).
/// Each of `names`' derivation in a base `kept` from an earlier run is
/// taken rather than evaluated; one it hasn't got (`None`), apart.
pub(super) fn evaluations(
    n: &Negative,
    names: &[String],
    side: &memory::Side,
    kept: Option<Vec<Option<String>>>,
) -> Result<Vec<Result<Output>>> {
    let work = &n.work.0;
    let trees = ["base", "negative"];
    let initial = initial_batch_size(memory::capacity());
    let whole = whole_trees_with(
        names,
        initial,
        || std::thread::sleep(OOM_RECLAIM_PAUSE),
        kept,
        |at, checks, label| eval_whole(&n.system, &work.join(at), checks, label),
    );
    let tasks: Vec<_> = trees
        .iter()
        .enumerate()
        .flat_map(|(t, at)| {
            let whole = &whole[t];
            names
                .iter()
                .enumerate()
                .filter(move |(i, _)| whole[*i].is_none())
                .map(move |(i, name)| (i, name, *at))
        })
        .collect();
    let mut apart = memory::parallel(&tasks, side, |(i, name, at), slot| {
        n.evaluate_in(
            slot,
            &work.join(at),
            &nix_string(name),
            &format!("{i}.{at}"),
        )
    })?
    .into_iter();
    let mut evals = Vec::with_capacity(2 * names.len());
    for given in &whole {
        for drv in given {
            evals.push(match drv {
                Some(drv) => Ok(evaluated(drv)),
                None => apart
                    .next()
                    .expect("an apart evaluation for each the whole didn't give"),
            });
        }
    }
    // Rooted as an apart evaluation roots its own, but only where the two
    // trees differ: no other derivation is built.
    for i in 0..names.len() {
        let (b, neg) = (&evals[i], &evals[names.len() + i]);
        let both = |o: &Result<Output>| o.as_ref().map(value).unwrap_or_default();
        if both(b) == both(neg) {
            continue;
        }
        for (t, at) in trees.iter().enumerate() {
            if let Some(drv) = &whole[t][i] {
                root(drv, &work.join("roots").join(format!("{i}.{at}")))?;
            }
        }
    }
    Ok(evals)
}
/// A check's evaluation as one apart would have ended, from the derivation
/// the whole evaluation gave it.
fn evaluated(drv: &str) -> Output {
    use std::os::unix::process::ExitStatusExt;
    Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: drv.as_bytes().to_vec(),
        stderr: Vec::new(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn each_name_is_asked_for_as_a_nix_string() {
        let names = ["a".to_owned(), "b\"c".to_owned(), "d${e}".to_owned()];
        let f = apply("x86_64-linux", &names);
        assert!(
            f.starts_with("o: let cs = o.checks.x86_64-linux or { };"),
            "{f}"
        );
        assert!(f.contains("builtins.tryEval cs.${n}.drvPath"), "{f}");
        assert!(f.ends_with(r#"in map drv [ "a" "b\"c" "d\${e}" ]"#), "{f}");
    }
    #[test]
    fn an_answer_is_one_string_or_null_for_each_name() {
        assert_eq!(
            read(br#"["/nix/store/a.drv",null]"#, 2),
            Some(vec![Some("/nix/store/a.drv".to_owned()), None])
        );
        assert_eq!(read(br#"["/nix/store/a.drv"]"#, 2), None);
        assert_eq!(read(br#"{"a":"/nix/store/a.drv"}"#, 1), None);
        assert_eq!(read(b"", 0), None);
    }
    #[test]
    fn batch_count_keeps_small_sets_whole_and_splits_large_sets() {
        let small = vec!["a".to_owned(); WHOLE_BATCH];
        assert_eq!(small.chunks(WHOLE_BATCH).count(), 1);
        let large = vec!["a".to_owned(); WHOLE_BATCH * 3 + 5];
        let sizes: Vec<usize> = large.chunks(WHOLE_BATCH).map(<[String]>::len).collect();
        assert_eq!(sizes, [WHOLE_BATCH, WHOLE_BATCH, WHOLE_BATCH, 5]);
    }

    fn ok_drvs(chunk: &[String]) -> Output {
        use std::os::unix::process::ExitStatusExt;
        let drvs: Vec<String> = chunk
            .iter()
            .map(|n| format!("/nix/store/{n}.drv"))
            .collect();
        Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: serde_json::to_vec(&drvs).unwrap(),
            stderr: Vec::new(),
        }
    }

    fn failed_status() -> Output {
        use std::os::unix::process::ExitStatusExt;
        Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    fn whole_trees(
        names: &[String],
        eval: impl FnMut(&str, &[String], &str) -> Result<Output>,
    ) -> [Vec<Option<String>>; 2] {
        whole_trees_with(names, WHOLE_BATCH, || {}, None, eval)
    }

    /// A tree evaluated with nothing tried yet, as the base is; how it was
    /// evaluated always covers every check, once.
    fn base_with(
        names: &[String],
        batch_size: usize,
        at: &str,
        eval: impl FnMut(&[String], &str) -> Result<Output>,
    ) -> (Vec<Option<String>>, bool) {
        let plan = [Part::Untried(names.len())];
        let mut noop = || {};
        let (out, any_ok, shape, _) =
            eval_chunks_with(names, &plan, batch_size, at, &mut noop, eval);
        assert_eq!(
            shape.iter().map(Part::len).sum::<usize>(),
            names.len(),
            "{shape:?}"
        );
        (out, any_ok)
    }

    fn short_of_memory(label: &str) -> Result<Output> {
        Err(err(format!(
            "{label} was stopped: the job ran short of memory"
        )))
    }

    #[test]
    fn initial_batch_size_uses_eight_on_16g_or_less_and_sixteen_above() {
        const G: i128 = 1 << 30;
        assert_eq!(initial_batch_size(None), SMALL_WHOLE_BATCH);
        assert_eq!(initial_batch_size(Some(8 * G)), SMALL_WHOLE_BATCH);
        assert_eq!(initial_batch_size(Some(15 * G + G / 2)), SMALL_WHOLE_BATCH);
        assert_eq!(initial_batch_size(Some(16 * G)), SMALL_WHOLE_BATCH);
        assert_eq!(initial_batch_size(Some(16 * G + 1)), WHOLE_BATCH);
        assert_eq!(initial_batch_size(Some(32 * G)), WHOLE_BATCH);
        assert_eq!(initial_batch_size(Some(62 * G)), WHOLE_BATCH);
    }

    #[test]
    fn batch_peak_key_buckets_into_per_batch_size_keys() {
        assert_eq!(batch_peak_key(1), "whole-2");
        assert_eq!(batch_peak_key(2), "whole-2");
        assert_eq!(batch_peak_key(3), "whole-4");
        assert_eq!(batch_peak_key(4), "whole-4");
        assert_eq!(batch_peak_key(5), "whole-8");
        assert_eq!(batch_peak_key(8), "whole-8");
        assert_eq!(batch_peak_key(9), "whole-16");
        assert_eq!(batch_peak_key(16), "whole-16");
    }

    /// The negative tree is evaluated in the runs the base took: the base's
    /// memory stops aren't run into again, one after another, before the
    /// negative's batches get as small as the base's did (#1730).
    #[test]
    fn the_negative_tree_is_evaluated_in_the_runs_the_base_took() {
        let mut names: Vec<String> = (0..WHOLE_BATCH - 1).map(|i| format!("c{i}")).collect();
        names.push("heavy".to_owned());
        let mut calls: Vec<(String, usize)> = Vec::new();
        let [base, negative] = whole_trees(&names, |at, c, l| {
            calls.push((at.to_owned(), c.len()));
            if c.iter().any(|n| n == "heavy") {
                short_of_memory(l)
            } else {
                Ok(ok_drvs(c))
            }
        });
        let sizes = |at: &str| -> Vec<usize> {
            calls
                .iter()
                .filter(|(t, _)| t == at)
                .map(|(_, n)| *n)
                .collect()
        };
        assert_eq!(sizes("base"), [16, 8, 8, 4, 4, 2, 2]);
        assert_eq!(sizes("negative"), [8, 4, 2]);
        assert_eq!(negative, base);
        assert_eq!(base.iter().filter(|d| d.is_none()).count(), 2);
    }

    /// A base kept from an earlier run isn't evaluated again: its checks'
    /// derivations are the kept ones, those it hasn't got evaluated apart,
    /// and the negative tree's tried from the first batch size, as nothing
    /// here says where the base's ran short. One kept for other names
    /// (another length) isn't taken.
    #[test]
    fn a_kept_base_is_not_evaluated_again() {
        let names: Vec<String> = (0..WHOLE_BATCH + 4).map(|i| format!("c{i}")).collect();
        let mut kept: Vec<Option<String>> = names
            .iter()
            .map(|n| Some(format!("/nix/store/{n}.drv")))
            .collect();
        kept[2] = None;
        let mut calls: Vec<(String, usize)> = Vec::new();
        let [base, negative] = whole_trees_with(
            &names,
            WHOLE_BATCH,
            || {},
            Some(kept.clone()),
            |at, c, _| {
                calls.push((at.to_owned(), c.len()));
                Ok(ok_drvs(c))
            },
        );
        assert_eq!(base, kept);
        assert_eq!(negative.iter().flatten().count(), names.len());
        assert_eq!(
            calls,
            [
                ("negative".to_owned(), WHOLE_BATCH),
                ("negative".to_owned(), 4)
            ]
        );
        calls.clear();
        let other = Some(kept[1..].to_vec());
        whole_trees_with(
            &names,
            WHOLE_BATCH,
            || {},
            other,
            |at, c, _| {
                calls.push((at.to_owned(), c.len()));
                Ok(ok_drvs(c))
            },
        );
        assert_eq!(calls.iter().filter(|(at, _)| at == "base").count(), 2);
    }

    /// What a fatal admission refusal (unknown memory limit) left untried is
    /// tried in one go in the negative tree, in batches, as if the base had
    /// never got to it.
    #[test]
    fn what_a_refusal_left_untried_the_next_tree_tries_in_batches() {
        let names: Vec<String> = (0..WHOLE_BATCH * 2 + 8).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<(String, usize)> = Vec::new();
        let [base, negative] = whole_trees(&names, |at, c, _| {
            calls.push((at.to_owned(), c.len()));
            if at == "base" && calls.len() > 1 {
                Err(err("memory limit is unknown (no cgroup)"))
            } else {
                Ok(ok_drvs(c))
            }
        });
        let sizes: Vec<_> = calls.iter().map(|(t, n)| (t.as_str(), *n)).collect();
        assert_eq!(
            sizes,
            [
                ("base", 16),
                ("base", 16),
                ("negative", 16),
                ("negative", 16),
                ("negative", 8)
            ]
        );
        assert_eq!(base.iter().filter(|d| d.is_some()).count(), 16);
        assert!(negative.iter().all(Option::is_some));
        let mut noop = || {};
        let (_, _, shape, _) = eval_chunks_with(
            &names,
            &[Part::Untried(names.len())],
            WHOLE_BATCH,
            "base",
            &mut noop,
            |c, _| {
                if c[0] == "c0" {
                    Ok(ok_drvs(c))
                } else {
                    Err(err("memory limit is unknown (no cgroup)"))
                }
            },
        );
        use Part::{Untried, Whole};
        assert_eq!(shape, [Whole(16), Untried(24)]);
    }

    /// A plan that isn't of these names, as one from another set would be,
    /// is no plan: everything is tried in batches.
    #[test]
    fn a_plan_of_other_names_is_none() {
        let names: Vec<String> = (0..8).map(|i| format!("c{i}")).collect();
        let mut calls = Vec::new();
        let plan = [Part::Apart(3)];
        let mut noop = || {};
        let (out, any_ok, shape, _) =
            eval_chunks_with(&names, &plan, 16, "base", &mut noop, |c, _| {
                calls.push(c.len());
                Ok(ok_drvs(c))
            });
        assert!(any_ok && out.iter().all(Option::is_some));
        assert_eq!((calls, shape), (vec![8], vec![Part::Whole(8)]));
    }

    #[test]
    fn memory_pressure_splits_batch_in_half_and_preserves_order() {
        let names: Vec<String> = (0..16).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<usize> = Vec::new();
        let (out, any_ok) = base_with(&names, 16, "base", |chunk, label| {
            calls.push(chunk.len());
            if chunk.len() > 8 {
                Err(err(format!(
                    "{label} was stopped: the job ran short of memory"
                )))
            } else {
                Ok(ok_drvs(chunk))
            }
        });
        assert!(any_ok);
        assert_eq!(calls, [16, 8, 8]);
        let expected: Vec<Option<String>> = (0..16)
            .map(|i| Some(format!("/nix/store/c{i}.drv")))
            .collect();
        assert_eq!(out, expected);
    }

    /// After an OOM forces a batch to split, subsequent untried batches start
    /// at the smaller size rather than repeating OOM thrash on every batch.
    #[test]
    fn oom_adapts_subsequent_batch_size_downward() {
        let names: Vec<String> = (0..24).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<usize> = Vec::new();
        let mut pauses = 0usize;
        let (out, any_ok, shape, adapted) = eval_chunks_with(
            &names,
            &[Part::Untried(names.len())],
            8,
            "base",
            &mut || pauses += 1,
            |chunk, label| {
                calls.push(chunk.len());
                if chunk.len() > 4 {
                    short_of_memory(label)
                } else {
                    Ok(ok_drvs(chunk))
                }
            },
        );
        assert!(any_ok);
        assert_eq!(adapted, 4);
        assert_eq!(pauses, 1);
        // Batch 1 (8) OOMs once -> 4 + 4; remaining 16 checks run directly as 4x4.
        assert_eq!(calls, [8, 4, 4, 4, 4, 4, 4]);
        assert_eq!(shape, vec![Part::Whole(4); 6]);
        assert!(out.iter().all(Option::is_some));
    }

    /// A reserve refusal on a large chunk (>= MIN_SPLIT_BATCH) splits to a
    /// smaller batch size rather than aborting all remaining batches in 3ms
    /// (#1685), without triggering an OOM reclaim pause.
    #[test]
    fn reserve_refusal_on_large_chunk_splits_instead_of_aborting_all() {
        let names: Vec<String> = (0..32).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<usize> = Vec::new();
        let mut pauses = 0usize;
        let (out, any_ok, _, adapted) = eval_chunks_with(
            &names,
            &[Part::Untried(names.len())],
            16,
            "base",
            &mut || pauses += 1,
            |chunk, _| {
                calls.push(chunk.len());
                if chunk.len() > 8 {
                    Err(err("10G free, under 12G reserve"))
                } else {
                    Ok(ok_drvs(chunk))
                }
            },
        );
        assert!(any_ok);
        assert_eq!(adapted, 8);
        assert_eq!(pauses, 0, "reserve refusal did not kill a child");
        // Batch 1 (16) refused -> splits to 8 + 8 and adapts batch size to 8;
        // remaining 16 checks run directly as 8 + 8.
        assert_eq!(calls, [16, 8, 8, 8, 8]);
        assert!(out.iter().all(Option::is_some));
    }

    #[test]
    fn recursive_split_isolates_heavy_pair_without_falling_back_whole_batch() {
        let names: Vec<String> = (0..8)
            .map(|i| {
                if i == 7 {
                    "heavy".to_owned()
                } else {
                    format!("c{i}")
                }
            })
            .collect();
        let mut calls: Vec<usize> = Vec::new();
        let (out, any_ok) = base_with(&names, 8, "base", |chunk, label| {
            calls.push(chunk.len());
            if chunk.iter().any(|n| n == "heavy") {
                Err(err(format!(
                    "{label} was stopped: the job ran short of memory"
                )))
            } else {
                Ok(ok_drvs(chunk))
            }
        });
        assert!(any_ok);
        // 8 -> [4 (ok), 4 (oom -> [2 (ok), 2 (oom -> apart)])]
        assert_eq!(calls, [8, 4, 4, 2, 2]);
        assert_eq!(
            out,
            vec![
                Some("/nix/store/c0.drv".into()),
                Some("/nix/store/c1.drv".into()),
                Some("/nix/store/c2.drv".into()),
                Some("/nix/store/c3.drv".into()),
                Some("/nix/store/c4.drv".into()),
                Some("/nix/store/c5.drv".into()),
                None,
                None,
            ]
        );
    }

    /// Persistent reserve refusal splits down to < MIN_SPLIT_BATCH and then
    /// aborts remaining batches cleanly, while fatal admission errors abort
    /// immediately without splitting.
    #[test]
    fn persistent_reserve_refusal_splits_then_aborts_and_fatal_aborts_immediately() {
        let names: Vec<String> = (0..16).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<usize> = Vec::new();
        let (out, any_ok) = base_with(&names, 8, "base", |chunk, _| {
            calls.push(chunk.len());
            Err(err("2G free, under 4G reserve: skipping bulk eval"))
        });
        assert!(!any_ok);
        assert_eq!(calls, [8, 4, 2]);
        assert_eq!(out, vec![None; 16]);

        for fatal in [
            "batch 1/2: memory limit is unknown (no cgroup)",
            "batch 1/2: evaluation reservation state unavailable (timeout); cannot verify reserve",
        ] {
            let mut fatal_calls: Vec<usize> = Vec::new();
            let (out, any_ok) = base_with(&names, 8, "base", |chunk, _| {
                fatal_calls.push(chunk.len());
                Err(err(fatal))
            });
            assert!(!any_ok, "{fatal}");
            assert_eq!(fatal_calls, [8], "{fatal}");
            assert_eq!(out, vec![None; 16], "{fatal}");
        }
    }

    #[test]
    fn non_memory_eval_error_falls_back_without_splitting() {
        let names: Vec<String> = (0..8).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<usize> = Vec::new();
        let (out, any_ok) = base_with(&names, 8, "base", |chunk, _| {
            calls.push(chunk.len());
            Ok(failed_status())
        });
        assert!(!any_ok);
        assert_eq!(calls, [8]);
        assert_eq!(out, vec![None; 8]);
    }

    #[test]
    fn all_subbatches_oom_returns_bulk_false() {
        let names: Vec<String> = (0..4).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<usize> = Vec::new();
        let (out, any_ok) = base_with(&names, 4, "base", |chunk, label| {
            calls.push(chunk.len());
            Err(err(format!(
                "{label} was stopped: the job ran short of memory"
            )))
        });
        assert!(!any_ok);
        assert_eq!(calls, [4, 2, 2]);
        assert_eq!(out, vec![None; 4]);
    }

    #[test]
    fn reserve_abort_mid_split_preserves_prior_results_and_pads_remaining() {
        let names: Vec<String> = (0..12).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<usize> = Vec::new();
        let (out, any_ok) = base_with(&names, 8, "base", |chunk, label| {
            calls.push(chunk.len());
            if chunk.len() == 8 {
                Err(err(format!(
                    "{label} was stopped: the job ran short of memory"
                )))
            } else if chunk[0] == "c0" {
                Ok(ok_drvs(chunk))
            } else {
                Err(err("2G free, under 4G reserve: skipping bulk eval"))
            }
        });
        assert!(any_ok);
        // 8 OOM -> 4 (c0..c3 ok), 4 (reserve -> splits to 2 -> reserve -> AbortAll).
        assert_eq!(calls, [8, 4, 4, 2]);
        assert_eq!(out.len(), 12);
        for (i, slot) in out.iter().enumerate() {
            if i < 4 {
                assert_eq!(
                    slot.as_deref(),
                    Some(format!("/nix/store/c{i}.drv").as_str())
                );
            } else {
                assert!(slot.is_none(), "slot {i} should be None: {slot:?}");
            }
        }
    }

    #[test]
    fn oom_reclaim_pause_is_brief_and_non_zero() {
        assert!(OOM_RECLAIM_PAUSE >= Duration::from_secs(1));
        assert!(OOM_RECLAIM_PAUSE <= Duration::from_secs(5));
    }
}
