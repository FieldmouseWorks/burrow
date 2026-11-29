//! Whose failing a proof's evaluation is: the PR's own (a verdict, the
//! proof failed) or the machine's (no verdict, asked again). An evaluation
//! is the PR's only when nix exited 1 by itself, said nothing a row of
//! [`EVAL_FAILURES`] gives the machine, and said something a row gives the
//! PR. Anything else, a failure no row names included, is the machine's:
//! a wrong FAIL blames a good PR and starts a fix job on nothing, while a
//! wrong broke only asks again.

/// Whose failing it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blame {
    /// The PR's own code doesn't evaluate: the proof failed.
    Pr,
    /// The machine failed, or no one can tell: no verdict.
    Machine,
}

/// What nix says when an evaluation fails, and whose failing it is: one
/// table, a test a row (`blame_tests`). The machine's rows win over the
/// PR's. A PR's row names what nix says of the code itself, never the
/// trace around it (`while evaluating` comes before a fetch's failure too).
pub const EVAL_FAILURES: &[(&str, Blame)] = &[
    // Fetching and the network.
    ("unable to download", Blame::Machine),
    ("while fetching", Blame::Machine),
    ("resolve host", Blame::Machine),
    ("timed out", Blame::Machine),
    // The daemon, the disk, memory and the process's limits.
    ("cannot connect to socket", Blame::Machine),
    ("No space left on device", Blame::Machine),
    ("lack of free disk space", Blame::Machine),
    ("out of memory", Blame::Machine),
    ("Too many open files", Blame::Machine),
    ("Permission denied", Blame::Machine),
    ("interrupted by the user", Blame::Machine),
    // The PR's flake: an attribute it doesn't have, code that doesn't
    // evaluate, a module system or an assertion that says no.
    ("does not provide attribute", Blame::Pr),
    ("error: attribute '", Blame::Pr),
    ("while calling the 'throw' builtin", Blame::Pr),
    ("undefined variable", Blame::Pr),
    ("syntax error", Blame::Pr),
    ("infinite recursion encountered", Blame::Pr),
    ("evaluation aborted", Blame::Pr),
    ("assertion '", Blame::Pr),
    ("Failed assertions:", Blame::Pr),
    ("The option `", Blame::Pr),
    ("called with unexpected argument", Blame::Pr),
    ("called without required argument", Blame::Pr),
    ("cannot coerce", Blame::Pr),
    ("was expected", Blame::Pr),
    ("is forbidden in pure evaluation mode", Blame::Pr),
];

/// Whose failing an evaluation is that exited with `code` (none: a signal)
/// after saying `said`.
pub fn eval(code: Option<i32>, said: &str) -> Blame {
    if code != Some(1) {
        return Blame::Machine;
    }
    let says = |whose: Blame| {
        EVAL_FAILURES
            .iter()
            .any(|(words, b)| *b == whose && said.contains(words))
    };
    if !says(Blame::Machine) && says(Blame::Pr) {
        Blame::Pr
    } else {
        Blame::Machine
    }
}

#[cfg(test)]
mod blame_tests {
    use super::*;

    /// One line nix says for each row, as it says it.
    const SAID: &[(&str, &str)] = &[
        (
            "unable to download",
            "error: unable to download 'https://github.com/x/y/archive/z.tar.gz': HTTP error 502",
        ),
        (
            "while fetching",
            "error:\n       … while fetching the input 'github:x/y'\n\n       error: could not read",
        ),
        (
            "resolve host",
            "error: unable to fetch: Could not resolve host: github.com",
        ),
        (
            "timed out",
            "error: Operation timed out after 300000 milliseconds",
        ),
        (
            "cannot connect to socket",
            "error: cannot connect to socket at '/nix/var/nix/daemon-socket/socket': Connection refused",
        ),
        (
            "No space left on device",
            "error: writing to file: No space left on device",
        ),
        (
            "lack of free disk space",
            "error: build of '/nix/store/a.drv' failed: lack of free disk space",
        ),
        ("out of memory", "error: out of memory"),
        (
            "Too many open files",
            "error: opening file '/nix/store/x': Too many open files",
        ),
        (
            "Permission denied",
            "error: opening lock file '/nix/var/nix/x': Permission denied",
        ),
        ("interrupted by the user", "error: interrupted by the user"),
        (
            "does not provide attribute",
            "error: flake 'abc' does not provide attribute 'legacyPackages.x86_64-linux.proofs.agents.drvPath'",
        ),
        (
            "error: attribute '",
            "error:\n       … while evaluating the attribute 'x'\n\n       error: attribute 'y' missing",
        ),
        (
            "while calling the 'throw' builtin",
            "error:\n       … while calling the 'throw' builtin\n\n       error: boom here",
        ),
        ("undefined variable", "error: undefined variable 'lib'"),
        ("syntax error", "error: syntax error, unexpected '}'"),
        (
            "infinite recursion encountered",
            "error: infinite recursion encountered",
        ),
        (
            "evaluation aborted",
            "error: evaluation aborted with the following error message: 'no'",
        ),
        ("assertion '", "error: assertion '(x == 1)' failed"),
        (
            "Failed assertions:",
            "error:\n       Failed assertions:\n       - burrow.x: no",
        ),
        (
            "The option `",
            "error: The option `burrow.nope' does not exist.",
        ),
        (
            "called with unexpected argument",
            "error: function 'mk' called with unexpected argument 'z'",
        ),
        (
            "called without required argument",
            "error: function 'mk' called without required argument 'y'",
        ),
        (
            "cannot coerce",
            "error: cannot coerce a set to a string: { }",
        ),
        (
            "was expected",
            "error: value is a set while a list was expected",
        ),
        (
            "is forbidden in pure evaluation mode",
            "error: access to absolute path '/etc' is forbidden in pure evaluation mode (use '--impure' to override)",
        ),
    ];

    #[test]
    fn each_row_blames_whom_it_says() {
        assert_eq!(SAID.len(), EVAL_FAILURES.len(), "a line for every row");
        for (words, whose) in EVAL_FAILURES {
            let (_, said) = SAID
                .iter()
                .find(|(w, _)| w == words)
                .unwrap_or_else(|| panic!("no line for {words:?}"));
            assert_eq!(eval(Some(1), said), *whose, "{said}");
        }
    }

    #[test]
    fn the_machines_rows_win_and_anything_else_is_the_machines() {
        // A fetch's trace says `while evaluating` too.
        let fetch = "error:\n       … while evaluating the flake outputs\n\n       error: unable to download 'https://x': HTTP error 503";
        assert_eq!(eval(Some(1), fetch), Blame::Machine);
        // Nothing a row names, a trace's own words included.
        assert_eq!(eval(Some(1), "error: something new"), Blame::Machine);
        let store = "error:\n       … while evaluating the attribute 'x'\n\n       error: getting status of '/nix/store/a-b': No such file or directory";
        assert_eq!(eval(Some(1), store), Blame::Machine);
        assert_eq!(eval(Some(1), ""), Blame::Machine);
        // A PR's words, but not nix's own exit 1: a signal, heavy, the shell.
        let pr = "error: undefined variable 'lib'";
        for code in [None, Some(0), Some(2), Some(75), Some(126), Some(137)] {
            assert_eq!(eval(code, pr), Blame::Machine, "{code:?}");
        }
    }
}
