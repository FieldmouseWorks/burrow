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
/// Each of `names`' derivation in `tree`, from one evaluation: None for a
/// check it couldn't give, to be evaluated apart; every one None where the
/// evaluation as a whole failed.
pub(super) fn drvs(system: &str, tree: &Path, names: &[String]) -> Vec<Option<String>> {
    let at = tree
        .file_name()
        .map_or_else(|| s(tree).to_owned(), |n| n.to_string_lossy().into_owned());
    let started = Instant::now();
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
    c.args([&format!("{}#.", s(tree)), "--apply", &apply(system, names)]);
    let got = match memory::guarded(
        c,
        &format!("all {} checks' evaluation in {at}", names.len()),
    ) {
        Ok(o) if o.status.success() => read(&o.stdout, names.len()),
        Ok(o) => {
            println!(
                "the checks didn't evaluate in one go in {at} ({}): evaluating each apart",
                o.status
            );
            classify::errors(&o.stderr);
            None
        }
        Err(e) => {
            println!("the checks didn't evaluate in one go in {at} ({e}): evaluating each apart");
            None
        }
    };
    let Some(got) = got else {
        return vec![None; names.len()];
    };
    let apart = got.iter().filter(|d| d.is_none()).count();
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
    got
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
    let whole: Vec<_> = trees
        .iter()
        .map(|at| drvs(&n.system, &work.join(at), names))
        .collect();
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
    })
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
}
