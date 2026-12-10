//! Which of the new tests the checks that passed with them on the old code
//! run: those a check's `testFiles` names, and, for a check with none, each
//! one without which the check's derivation changes or doesn't evaluate.
//! What no check runs is unrun.
use super::*;

/// What a check gave in a tree without one of the new tests.
enum Without {
    /// Its derivation.
    Drv(String),
    /// Its evaluation, on its own, which failed.
    Failed(Output),
}
impl Negative {
    /// `qs`' derivations in `tree`'s checks, in one evaluation, as a JSON
    /// list.
    fn eval_many(&self, tree: &Path, qs: &[&str]) -> Command {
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
        let each: Vec<String> = qs
            .iter()
            .map(|q| format!("(o.checks.{}.{q}.drvPath)", self.system))
            .collect();
        c.args([
            &format!("{}#.", s(tree)),
            "--apply",
            &format!("o: [ {} ]", each.join(" ")),
        ]);
        c
    }
    /// Checks `ks`' derivations in the tree without the `j`th new test, each
    /// rooted. Several are one evaluation, which fails as a whole (to be
    /// split, [`planner::batch::bisect`]); one alone is evaluated as it
    /// always was, and a failure of it kept to judge.
    fn without(
        &self,
        slot: &memory::Slot,
        work: &Path,
        j: usize,
        ks: &[usize],
        targets: &[Target],
    ) -> Result<Vec<Without>> {
        let tree = work.join(format!("one/{j}/negative"));
        if let [k] = ks[..] {
            let o = self.evaluate_in(slot, &tree, &targets[k].q, &format!("one-{j}-{k}"))?;
            return Ok(vec![if o.status.success() {
                Without::Drv(value(&o))
            } else {
                Without::Failed(o)
            }]);
        }
        let qs: Vec<&str> = ks.iter().map(|&k| targets[k].q.as_str()).collect();
        let what = format!("{} checks' evaluation in {}", ks.len(), s(&tree));
        let mut c = self.eval_many(&tree, &qs);
        planner::batch::capped(&mut c, qs.len());
        let o = slot.output(c, &what)?;
        if !o.status.success() {
            if planner::batch::out_of_heap(&String::from_utf8_lossy(&o.stderr)) {
                return Err(Box::new(planner::batch::OutOfHeap(format!(
                    "{what} ran out of its heap"
                ))));
            }
            return Err(err(format!("{what} failed")));
        }
        let drvs: Vec<String> = serde_json::from_slice(&o.stdout)?;
        for (&k, drv) in ks.iter().zip(&drvs) {
            root(drv, &work.join("roots").join(format!("one-{j}-{k}")))?;
        }
        Ok(drvs.into_iter().map(Without::Drv).collect())
    }
}
#[expect(clippy::too_many_lines, reason = "legacy; split by job")]
pub(super) fn coverage(
    n: &mut Negative,
    targets: &[Target],
    added: &[String],
    revision: (&str, &str, &str, &str),
    side: &memory::Side,
) -> Result<()> {
    let (fork, head, tree, when) = revision;
    let work = n.work.0.clone();
    let qs = targets
        .iter()
        .map(|t| t.q.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let apply = format!(
        "o: map (n: (o.checks.{}.${{n}} or {{ }}).testFiles or null) [ {qs} ]",
        n.system
    );
    let o = output(cmd(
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
            &format!("{}#.", s(&work.join("base"))),
            "--apply",
            &apply,
        ],
    ))?;
    if !o.status.success() {
        classify::errors(&o.stderr);
        return Err(err(
            "which tests the checks run doesn't evaluate on the base, so it can't tell",
        ));
    }
    let all_runs: Vec<serde_json::Value> = serde_json::from_slice(&o.stdout)?;
    let mut covered = Vec::new();
    let mut undeclared = Vec::new();
    for (k, t) in targets.iter().enumerate() {
        // Preserve the JSON type: the string "null" is invalid metadata,
        // not an absent declaration.
        let runs = all_runs.get(k).unwrap_or(&serde_json::Value::Null);
        let Some(globs) = parse_test_files(runs) else {
            undeclared.push(k);
            continue;
        };
        let Ok(globs) = globs else {
            return Err(err(format!(
                "{}'s testFiles isn't a list of paths from the repo's root, so it can't tell",
                t.drv
            )));
        };
        let globs: Vec<_> = globs.iter().map(|v| format!(":(glob){v}")).collect();
        let refs: Vec<_> = globs.iter().map(String::as_str).collect();
        if !refs.is_empty() {
            covered.extend(diff(fork, head, true, &refs)?);
        }
    }
    if !undeclared.is_empty() {
        fs::create_dir(work.join("one"))?;
        for (j, f) in added.iter().enumerate() {
            let index = work.join(format!("one/{j}.index"));
            checked(index_git(&index, &["read-tree", tree]))?;
            // What the fork had at f: a file, nothing, or a directory the
            // PR made a file of (#1426), put back file by file.
            let was = nul(&checked(git(&[
                "--literal-pathspecs",
                "ls-tree",
                "-r",
                "-z",
                "--format=%(objectmode),%(objectname),%(path)",
                fork,
                "--",
                f,
            ]))?)?;
            checked(index_git(
                &index,
                &["update-index", "--force-remove", "--", f],
            ))?;
            for at in &was {
                checked(index_git(
                    &index,
                    &["update-index", "--add", "--cacheinfo", at],
                ))?;
            }
            let one = string(index_git(&index, &["write-tree"]))?;
            let one = negative_commit(&one, fork, head, when, ", but one")?;
            let dir = work.join(format!("one/{j}"));
            fs::create_dir(&dir)?;
            checkout(&one, &dir.join("negative"))?;
            std::os::unix::fs::symlink(work.join("negative"), dir.join("base"))?;
        }
        // Each tree's checks in batches of one evaluation each, a batch
        // that fails split until the check that fails is alone.
        let u = undeclared.len();
        let size = planner::batch::size()?;
        let batches = (0..added.len())
            .flat_map(|j| planner::batch::chunks(j * u..(j + 1) * u, size))
            .collect();
        let evals = planner::batch::bisect(added.len() * u, batches, |round| {
            memory::parallel_batches(round, side, |range, slot| {
                let ks: Vec<usize> = range.clone().map(|t| undeclared[t % u]).collect();
                n.without(slot, &work, range.start / u, &ks, targets)
            })
        })?;
        for j in 0..added.len() {
            for (at, k) in undeclared.iter().enumerate() {
                let got=evals[j*u+at].as_ref().map_err(|e|err(format!("check {}'s evaluation without {} left nothing to read, so it can't tell: {e}",targets[*k].name,added[j])))?;
                match got {
                    Without::Failed(o) => {
                        println!(
                            "check {} doesn't evaluate without {}:",
                            targets[*k].name, added[j]
                        );
                        classify::errors(&o.stderr);
                        let dir = work.join(format!("one/{j}"));
                        n.failed_there(
                            o,
                            &dir.join("negative"),
                            &dir.join("base"),
                            Some(&targets[*k].q),
                        )?;
                        covered.push(added[j].clone());
                        break;
                    }
                    Without::Drv(drv) if *drv != targets[*k].drv => {
                        covered.push(added[j].clone());
                        break;
                    }
                    Without::Drv(_) => {}
                }
            }
        }
    }
    n.unrun = added
        .iter()
        .filter(|f| !covered.contains(f))
        .cloned()
        .collect();
    n.unrun.sort();
    n.unrun.dedup();
    Ok(())
}
/// Parses a check's `testFiles` metadata: `None` when absent (`null`),
/// `Some(Ok(paths))` when a valid list of repo-relative globs, or `Some(Err)`
/// on malformed metadata.
fn parse_test_files(v: &serde_json::Value) -> Option<Result<Vec<String>>> {
    if v.is_null() {
        return None;
    }
    let Some(arr) = v.as_array() else {
        return Some(Err(err("not an array")));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Some(Err(err("not a string")));
        };
        if s.is_empty()
            || s.starts_with([':', '/'])
            || s.chars().any(char::is_control)
            || s.split('/').any(|part| part == "..")
        {
            return Some(Err(err("invalid testFiles glob")));
        }
        out.push(s.to_owned());
    }
    Some(Ok(out))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_test_files_preserves_null_and_rejects_bad_paths() {
        assert!(parse_test_files(&serde_json::Value::Null).is_none());
        assert_eq!(
            parse_test_files(&serde_json::json!([])).unwrap().unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_test_files(&serde_json::json!(["tests/**", "foo/bar.rs"]))
                .unwrap()
                .unwrap(),
            ["tests/**", "foo/bar.rs"]
        );
        for bad in [
            serde_json::json!("null"),
            serde_json::json!([""]),
            serde_json::json!([":(glob)tests/**"]),
            serde_json::json!(["/etc/passwd"]),
            serde_json::json!(["../outside"]),
            serde_json::json!(["a\nb"]),
            serde_json::json!([123]),
        ] {
            assert!(parse_test_files(&bad).unwrap().is_err(), "{bad}");
        }
    }
}
