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
use std::time::Instant;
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
/// Smallest batch size eligible to split in half after a memory-pressure stop:
/// every resulting sub-batch evaluates at least 2 checks, while smaller chunks
/// fall back directly to per-check evaluation (`apart`).
const MIN_SPLIT_BATCH: usize = 4;

fn is_memory_stop(msg: &str) -> bool {
    msg.contains("ran short of memory")
}

fn is_admission_abort(msg: &str) -> bool {
    msg.contains("reserve") || msg.contains("memory limit is unknown")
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

fn print_batch_split(total: usize, idx: usize, at: &str, left: usize, right: usize) {
    let count = left + right;
    if total == 1 {
        println!(
            "the checks ran short of memory in {at} ({count} checks): splitting into {left} + {right}"
        );
    } else {
        println!(
            "batch {}/{total} ran short of memory in {at} ({count} checks): splitting into {left} + {right}",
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
/// most [`WHOLE_BATCH`] checks so a single `nix eval` never accumulates all
/// checks' NixOS evaluations before finishing, a batch stopped for memory
/// pressure binary-split in half down to [`MIN_SPLIT_BATCH`] before falling
/// back to `None` (evaluated apart). The negative tree is evaluated in the
/// runs the base's took ([`Part`]), and not at all in one go if none of the
/// base's went.
fn whole_trees(
    names: &[String],
    mut eval: impl FnMut(&str, &[String], &str) -> Result<Output>,
) -> [Vec<Option<String>>; 2] {
    let untried = [Part::Untried(names.len())];
    let (base, base_ok, shape) = eval_chunks_with(names, &untried, WHOLE_BATCH, "base", |c, l| {
        eval("base", c, l)
    });
    let negative = if base_ok {
        eval_chunks_with(names, &shape, WHOLE_BATCH, "negative", |c, l| {
            eval("negative", c, l)
        })
        .0
    } else {
        vec![None; names.len()]
    };
    [base, negative]
}

/// `checks`' derivations in `tree`, in one evaluation under
/// [`memory::guarded`].
fn eval_whole(system: &str, tree: &Path, checks: &[String], label: &str) -> Result<Output> {
    let mut c = cmd(
        "nix",
        &[
            "eval",
            "--no-update-lock-file",
            "--option",
            "eval-cache",
            "false",
            "--log-format",
            "internal-json",
            "--json",
        ],
    );
    c.args([&format!("{}#.", s(tree)), "--apply", &apply(system, checks)]);
    memory::guarded(c, label)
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
        self.shape.push(part);
    }
}

fn eval_chunk(
    chunk: &[String],
    (total, idx): (usize, usize),
    at: &str,
    got: &mut Got,
    eval: &mut impl FnMut(&[String], &str) -> Result<Output>,
) -> ChunkOutcome {
    let label = if total == 1 {
        format!("all {} checks' evaluation in {at}", chunk.len())
    } else {
        format!(
            "batch {}/{total} ({} checks) evaluation in {at}",
            idx + 1,
            chunk.len()
        )
    };
    match eval(chunk, &label) {
        Ok(o) if o.status.success() => {
            if let Some(drvs) = read(&o.stdout, chunk.len()) {
                got.whole(drvs);
                return ChunkOutcome::Continue;
            }
            print_batch_fallback(total, idx, at, chunk.len(), &o.status.to_string());
            got.left(Part::Apart(chunk.len()));
            ChunkOutcome::Continue
        }
        Ok(o) => {
            print_batch_fallback(total, idx, at, chunk.len(), &o.status.to_string());
            classify::errors(&o.stderr);
            got.left(Part::Apart(chunk.len()));
            ChunkOutcome::Continue
        }
        Err(e) => {
            let msg = e.to_string();
            if is_admission_abort(&msg) {
                print_batch_fallback(total, idx, at, chunk.len(), &msg);
                got.left(Part::Untried(chunk.len()));
                return ChunkOutcome::AbortAll;
            }
            if is_memory_stop(&msg) && chunk.len() >= MIN_SPLIT_BATCH {
                let mid = chunk.len() / 2;
                print_batch_split(total, idx, at, mid, chunk.len() - mid);
                if matches!(
                    eval_chunk(&chunk[..mid], (total, idx), at, got, eval),
                    ChunkOutcome::AbortAll
                ) {
                    return ChunkOutcome::AbortAll;
                }
                return eval_chunk(&chunk[mid..], (total, idx), at, got, eval);
            }
            print_batch_fallback(total, idx, at, chunk.len(), &msg);
            got.left(Part::Apart(chunk.len()));
            ChunkOutcome::Continue
        }
    }
}

fn eval_chunks_with(
    names: &[String],
    plan: &[Part],
    batch_size: usize,
    at: &str,
    mut eval: impl FnMut(&[String], &str) -> Result<Output>,
) -> (Vec<Option<String>>, bool, Vec<Part>) {
    if names.is_empty() {
        return (Vec::new(), true, Vec::new());
    }
    let started = Instant::now();
    // The plan's runs, each in one go (`true`) or apart; what it hasn't
    // tried, in batches. One that isn't of these names is none.
    let untried = [Part::Untried(names.len())];
    let plan = if plan.iter().map(Part::len).sum::<usize>() == names.len() {
        plan
    } else {
        &untried
    };
    let mut runs: Vec<(usize, bool)> = Vec::new();
    for part in plan {
        match *part {
            Part::Whole(n) => runs.push((n, true)),
            Part::Apart(n) => runs.push((n, false)),
            Part::Untried(n) => {
                let mut left = n;
                while left > 0 {
                    let k = left.min(batch_size.max(1));
                    runs.push((k, true));
                    left -= k;
                }
            }
        }
    }
    let total = runs.iter().filter(|(_, whole)| *whole).count();
    let mut got = Got::default();
    let mut idx = 0;
    for (n, whole) in runs {
        let from = got.drvs.len();
        if !whole {
            got.left(Part::Apart(n));
            continue;
        }
        let chunk = &names[from..from + n];
        let outcome = eval_chunk(chunk, (total, idx), at, &mut got, &mut eval);
        idx += 1;
        if matches!(outcome, ChunkOutcome::AbortAll) {
            let rest = names.len() - got.drvs.len();
            if rest > 0 {
                got.left(Part::Untried(rest));
            }
            break;
        }
    }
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
    (got.drvs, got.any_bulk_ok, got.shape)
}
/// Every check's evaluation on the base, then every check's on the
/// negative tree, as the run compares them: each tree in one evaluation,
/// one after the other, the negative's in the runs the base's took
/// ([`Part`]); what that can't give, apart as before, side by side (a
/// check's two weigh the same, so side by side a big one would be twice).
pub(super) fn evaluations(
    n: &Negative,
    names: &[String],
    side: &memory::Side,
) -> Result<Vec<Result<Output>>> {
    let work = &n.work.0;
    let trees = ["base", "negative"];
    let whole = whole_trees(names, |at, checks, label| {
        eval_whole(&n.system, &work.join(at), checks, label)
    });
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

    /// A tree evaluated with nothing tried yet, as the base is; how it was
    /// evaluated always covers every check, once.
    fn base_with(
        names: &[String],
        batch_size: usize,
        at: &str,
        eval: impl FnMut(&[String], &str) -> Result<Output>,
    ) -> (Vec<Option<String>>, bool) {
        let plan = [Part::Untried(names.len())];
        let (out, any_ok, shape) = eval_chunks_with(names, &plan, batch_size, at, eval);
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

    /// What an admission refusal left untried is tried in one go in the
    /// negative tree, in batches, as if the base had never got to it.
    #[test]
    fn what_a_refusal_left_untried_the_next_tree_tries_in_batches() {
        let names: Vec<String> = (0..WHOLE_BATCH * 2 + 8).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<(String, usize)> = Vec::new();
        let [base, negative] = whole_trees(&names, |at, c, _| {
            calls.push((at.to_owned(), c.len()));
            if at == "base" && calls.len() > 1 {
                Err(err("1G free, under 10G reserve"))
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
        let (_, _, shape) = eval_chunks_with(
            &names,
            &[Part::Untried(names.len())],
            WHOLE_BATCH,
            "base",
            |c, _| {
                if c[0] == "c0" {
                    Ok(ok_drvs(c))
                } else {
                    Err(err("1G free, under 10G reserve"))
                }
            },
        );
        use Part::{Untried, Whole};
        assert_eq!(shape, [Whole(16), Untried(16), Untried(8)]);
    }

    /// A plan that isn't of these names, as one from another set would be,
    /// is no plan: everything is tried in batches.
    #[test]
    fn a_plan_of_other_names_is_none() {
        let names: Vec<String> = (0..8).map(|i| format!("c{i}")).collect();
        let mut calls = Vec::new();
        let plan = [Part::Apart(3)];
        let (out, any_ok, shape) = eval_chunks_with(&names, &plan, 16, "base", |c, _| {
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

    #[test]
    fn reserve_error_aborts_remaining_batches_without_splitting() {
        let names: Vec<String> = (0..16).map(|i| format!("c{i}")).collect();
        let mut calls: Vec<usize> = Vec::new();
        let (out, any_ok) = base_with(&names, 8, "base", |chunk, _| {
            calls.push(chunk.len());
            Err(err("2G free, under 4G reserve: skipping bulk eval"))
        });
        assert!(!any_ok);
        assert_eq!(calls, [8]);
        assert_eq!(out, vec![None; 16]);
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
        assert_eq!(calls, [8, 4, 4]);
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
}
