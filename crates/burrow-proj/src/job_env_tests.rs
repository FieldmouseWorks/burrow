//! Tests whose code reads the environment a proj job runs in, run apart from
//! it: in a child of their own test binary, started as CI starts it.
//!
//! Some of proj's code takes what it does from that environment, in process:
//! a job started from inside another (`PROJ_JOB`, cmd/run.rs) inherits that
//! job's automation, and one it doesn't know fails closed to automated. Run
//! inside a job, a test's manual start is then automated work its fixture's
//! policy parks, and its turn waits for a slot forever. Removing the
//! variables from the test process would race the tests running beside it; a
//! child has an environment of its own. `tests/host_jobs.rs` takes this file
//! too, so the same rules hold for its in-process starts.

use std::process::Command;
use std::time::Duration;

/// What a job's unit gives everything it runs that CI gives nothing, besides
/// the `PROJ_*` variables `burrow_test::command` drops: systemd's own, which
/// say a machine unit runs it (cmd/starter.rs), and a GitHub login.
const UNIT: [&str; 4] = [
    "INVOCATION_ID",
    "SYSTEMD_EXEC_PID",
    "GH_TOKEN",
    "GITHUB_TOKEN",
];

/// The test a child of [`apart`] runs, there.
const APART: &str = "BURROW_PROJ_TEST_APART";

/// A backstop: every test run here ends in seconds, and one that waits
/// forever fails at this instead of holding its build until Nix's timeout.
const DEADLINE: Duration = Duration::from_secs(300);

/// A job's environment, as its unit gives it: the variables of one that
/// change what proj's code does, none naming anything on this machine.
const JOB: [(&str, &str); 11] = [
    ("PROJ_CONFIG", "/nonexistent/proj.json"),
    ("PROJ_JOB", "ambient-job"),
    ("PROJ_DIR", "/nonexistent/job"),
    ("PROJ_SELF", "/bin/false"),
    ("PROJ_ROLE", "fix"),
    ("PROJ_SCRATCH", "/nonexistent/scratch"),
    ("PROJ_HOST_JOBS_SOCKET", "/nonexistent/host-jobs.sock"),
    ("PROJ_PROBE_SOCKET", "/nonexistent/probe.sock"),
    ("INVOCATION_ID", "0123456789abcdef0123456789abcdef"),
    ("SYSTEMD_EXEC_PID", "99999"),
    ("GH_TOKEN", "job-token"),
];

/// This test binary, to run `tests` exactly, in an environment of the
/// caller's making: the `PROJ_*` variables this one has are dropped.
fn rerun(tests: &[&str]) -> Command {
    let mut child = burrow_test::command(std::env::current_exe().unwrap());
    child.args(["--exact", "--nocapture"]).args(tests);
    child
}

/// Run `child` to its end and require that `tests` passed, every one.
fn passed(mut child: Command, tests: &[&str], how: &str) {
    let ran = burrow_test::output_within(&mut child, DEADLINE);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&ran.output.stdout),
        String::from_utf8_lossy(&ran.output.stderr)
    );
    assert!(
        !ran.killed,
        "{tests:?}, {how}, ran past {DEADLINE:?}:\n{said}"
    );
    let all = format!("test result: ok. {} passed", tests.len());
    assert!(
        ran.output.status.success() && said.contains(&all),
        "{tests:?}, {how}:\n{said}"
    );
}

/// Whether the calling test has run apart from the job's environment, in a
/// child: true where it was called, which has nothing left to do, and false
/// in the child, which goes on to run it. Its test thread names the test.
pub(crate) fn apart() -> bool {
    let thread = std::thread::current();
    let test = thread.name().expect("a test's thread is named for it");
    if std::env::var_os(APART).is_some_and(|t| t == test) {
        return false;
    }
    let mut child = rerun(&[test]);
    for var in UNIT {
        child.env_remove(var);
    }
    child.env(APART, test);
    passed(child, &[test], "run apart from the job environment");
    true
}

/// Run `tests` in a child of this test binary given a job's environment
/// ([`JOB`]): each passes, as it does in CI.
pub(crate) fn under_a_job(tests: &[&str]) {
    let mut child = rerun(tests);
    child.envs(JOB).env_remove(APART);
    passed(child, tests, "inside a job");
}
