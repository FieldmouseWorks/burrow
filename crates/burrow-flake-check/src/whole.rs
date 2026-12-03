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
const WHOLE_BATCH: usize = 24;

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

/// Each of `names`' derivation in `tree`, evaluated in batches of at most
/// [`WHOLE_BATCH`] checks so a single `nix eval` never accumulates all checks'
/// NixOS evaluations before finishing: `None` for a check or batch it couldn't
/// give, to be evaluated apart. Returns the derivations alongside whether at
/// least one bulk batch succeeded.
pub(super) fn drvs(system: &str, tree: &Path, names: &[String]) -> (Vec<Option<String>>, bool) {
    drvs_batched(system, tree, names, WHOLE_BATCH)
}

fn drvs_batched(
    system: &str,
    tree: &Path,
    names: &[String],
    batch_size: usize,
) -> (Vec<Option<String>>, bool) {
    if names.is_empty() {
        return (Vec::new(), true);
    }
    let at = tree
        .file_name()
        .map_or_else(|| s(tree).to_owned(), |n| n.to_string_lossy().into_owned());
    let started = Instant::now();
    let mut out = Vec::with_capacity(names.len());
    let mut any_bulk_ok = false;
    let chunks: Vec<&[String]> = names.chunks(batch_size.max(1)).collect();
    let total = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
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
        c.args([&format!("{}#.", s(tree)), "--apply", &apply(system, chunk)]);
        let label = if total == 1 {
            format!("all {} checks' evaluation in {at}", chunk.len())
        } else {
            format!(
                "batch {}/{total} ({} checks) evaluation in {at}",
                idx + 1,
                chunk.len()
            )
        };
        match memory::guarded(c, &label) {
            Ok(o) if o.status.success() => {
                if let Some(got) = read(&o.stdout, chunk.len()) {
                    any_bulk_ok = true;
                    out.extend(got);
                    continue;
                }
                print_batch_fallback(total, idx, &at, chunk.len(), &o.status.to_string());
                out.extend(std::iter::repeat_n(None, chunk.len()));
            }
            Ok(o) => {
                print_batch_fallback(total, idx, &at, chunk.len(), &o.status.to_string());
                classify::errors(&o.stderr);
                out.extend(std::iter::repeat_n(None, chunk.len()));
            }
            Err(e) => {
                let msg = e.to_string();
                print_batch_fallback(total, idx, &at, chunk.len(), &msg);
                out.extend(std::iter::repeat_n(None, chunk.len()));
                if msg.contains("reserve") || msg.contains("memory limit is unknown") {
                    out.resize(names.len(), None);
                    break;
                }
            }
        }
    }
    if any_bulk_ok {
        let apart = out.iter().filter(|d| d.is_none()).count();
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
    (out, any_bulk_ok)
}
/// Every check's evaluation on the base, then every check's on the
/// negative tree, as the run compares them: each tree in one evaluation,
/// one after the other; what that can't give, apart as before, side by
/// side (a check's two weigh the same, so side by side a big one would be
/// twice).
pub(super) fn evaluations(
    n: &Negative,
    names: &[String],
    side: &memory::Side,
) -> Result<Vec<Result<Output>>> {
    let work = &n.work.0;
    let trees = ["base", "negative"];
    let (base_drvs, base_ok) = drvs(&n.system, &work.join("base"), names);
    let neg_drvs = if base_ok {
        drvs(&n.system, &work.join("negative"), names).0
    } else {
        vec![None; names.len()]
    };
    let whole = [base_drvs, neg_drvs];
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
}
