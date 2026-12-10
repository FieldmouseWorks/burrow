//! A base whose same check fails too. On a red default branch every PR's
//! base fails, so a fix carrying new tests could never show them catching
//! anything, and nothing could turn the branch green through the train.
//! libtest's log still can: the negative tree is the base with the PR's
//! test files, so a test that fails there, in a test binary whose own run
//! on the base ended `test result: ok`, failed on the new tests. A binary
//! with any failure of the base's says nothing: that failure runs in the
//! same process, and what it leaves (a poisoned lock, a stray file) can
//! fail a neighbour as the scheduling falls.
use std::collections::BTreeSet;

/// What a libtest log shows: each test binary whose summary said `ok`, by
/// its `Running` line, and each test that failed, with the binary it ran in.
#[derive(Default)]
struct Run {
    green: BTreeSet<String>,
    failed: BTreeSet<(String, String)>,
}

/// A log line without the `NAME> ` prefix Nix's `-L` gives a builder's lines.
fn body(line: &str) -> &str {
    let line = line.trim();
    match line.split_once(' ') {
        Some((first, rest)) if first.ends_with('>') => rest.trim_start(),
        _ => line,
    }
}

fn run(log: &[u8]) -> Run {
    let text = super::classify::plain(&String::from_utf8_lossy(log));
    let mut run = Run::default();
    let mut binary: Option<String> = None;
    for line in text.lines().map(body) {
        if let Some(rest) = line.strip_prefix("Running ") {
            binary = Some(rest.trim().to_owned());
        } else if line.starts_with("Doc-tests ") {
            // A section of its own: a binary that died before its summary
            // isn't given the doctests' one.
            binary = None;
        } else if let Some(summary) = line.strip_prefix("test result: ") {
            let b = binary.take();
            if summary.starts_with("ok.") {
                run.green.extend(b);
            }
        } else if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|l| l.strip_suffix(" ... FAILED"))
            .filter(|n| !n.is_empty() && !n.contains(char::is_whitespace))
            && let Some(b) = &binary
        {
            run.failed.insert((b.clone(), name.to_owned()));
        }
    }
    run
}

/// The tests that failed on the negative tree in a binary whose run on the
/// base ended `test result: ok`: the new tests' own failures. None where
/// the logs show no such test, as when the base failed in that binary, its
/// run was cut short before it, or the tests didn't build.
pub(super) fn own_failures(negative: &[u8], base: &[u8]) -> Vec<String> {
    let (negative, base) = (run(negative), run(base));
    negative
        .failed
        .iter()
        .filter(|(binary, _)| base.green.contains(binary))
        .map(|(_, name)| name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::own_failures;

    const FLOW: &str = "Running unittests src/lib.rs (target/debug/deps/flow-1a)";
    const GITHUB: &str = "Running unittests src/lib.rs (target/debug/deps/github-2b)";

    fn log(lines: &[&str]) -> Vec<u8> {
        lines
            .iter()
            .map(|l| format!("conary-test> {l}\n"))
            .collect::<String>()
            .into_bytes()
    }

    /// #812's run: the new test fails in a binary the base ran whole, while
    /// the base's own failures are elsewhere.
    #[test]
    fn a_new_failure_in_a_binary_the_base_ran_whole_is_the_new_tests() {
        let negative = log(&[
            FLOW,
            "test retire::old ... ok",
            "test retire::new ... FAILED",
            "test result: FAILED. 1 passed; 1 failed",
        ]);
        let base = log(&[
            FLOW,
            "test retire::old ... ok",
            "test result: ok. 1 passed; 0 failed",
            GITHUB,
            "test kept::whole ... FAILED",
            "test result: FAILED. 0 passed; 1 failed",
        ]);
        assert_eq!(own_failures(&negative, &base), ["retire::new"]);
    }

    /// Failing on the base too, a test's failure isn't the new tests'.
    #[test]
    fn a_test_failing_on_the_base_too_is_not_the_new_tests() {
        let failing = log(&[
            GITHUB,
            "test kept::whole ... FAILED",
            "test result: FAILED. 0 passed; 1 failed",
        ]);
        assert!(own_failures(&failing, &failing).is_empty());
    }

    /// A binary the base never finished (its run cut short by an earlier
    /// failure, or its tests not building) says nothing of a test in it.
    #[test]
    fn a_binary_the_base_never_finished_says_nothing() {
        let negative = log(&[
            GITHUB,
            "test kept::whole ... FAILED",
            "test result: FAILED. 0 passed; 1 failed",
        ]);
        let cut_short = log(&[
            FLOW,
            "test retire::old ... FAILED",
            "test result: FAILED. 0 passed; 1 failed",
        ]);
        let unfinished = log(&[GITHUB, "test kept::whole ... ok"]);
        assert!(own_failures(&negative, &cut_short).is_empty());
        assert!(own_failures(&negative, &unfinished).is_empty());
        assert!(own_failures(&negative, b"error: could not compile").is_empty());
    }

    /// The same test name in another binary is another test.
    #[test]
    fn a_failure_is_matched_within_its_own_binary() {
        let negative = log(&[
            GITHUB,
            "test tests::one ... FAILED",
            "test result: FAILED. 0 passed; 1 failed",
        ]);
        let base = log(&[
            FLOW,
            "test tests::one ... FAILED",
            "test result: FAILED. 0 passed; 1 failed",
            GITHUB,
            "test tests::one ... ok",
            "test result: ok. 1 passed; 0 failed",
        ]);
        assert_eq!(own_failures(&negative, &base), ["tests::one"]);
    }

    /// Another test failing beside the base's own failure in one binary
    /// can be that failure's doing (a poisoned lock, what it left behind),
    /// so a binary the base failed in says nothing, a summary in any case.
    #[test]
    fn a_binary_the_base_failed_in_says_nothing() {
        let negative = log(&[
            GITHUB,
            "test kept::other ... FAILED",
            "test result: FAILED. 0 passed; 1 failed",
        ]);
        let base = log(&[
            GITHUB,
            "test kept::whole ... FAILED",
            "test kept::other ... ok",
            "test result: FAILED. 1 passed; 1 failed",
        ]);
        assert!(own_failures(&negative, &base).is_empty());
        // Its failure's own line lost to interleaved output, the summary
        // still says the base failed there.
        let interleaved = log(&[
            GITHUB,
            "test kept::other ... ok",
            "test kept::whole ... some output FAILED",
            "test result: FAILED. 1 passed; 1 failed",
        ]);
        assert!(own_failures(&negative, &interleaved).is_empty());
    }

    /// A base binary that died before its summary (a stack overflow, the
    /// OOM killer) isn't green by the doctests' summary that follows it.
    #[test]
    fn a_binary_that_died_before_its_summary_is_not_green() {
        let negative = log(&[
            GITHUB,
            "test kept::whole ... FAILED",
            "test result: FAILED. 0 passed; 1 failed",
        ]);
        let died = log(&[
            GITHUB,
            "test kept::whole ... FAILED",
            "Doc-tests conary_github",
            "test result: ok. 0 passed; 0 failed",
        ]);
        assert!(own_failures(&negative, &died).is_empty());
    }
}
