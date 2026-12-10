//! A stall's preflight, a pass at a time: a failed unit systemd shows
//! recovered costs its source's kick, not a job; any other stall's job is
//! told what the machine said of it just before it started; and a look
//! that can't be read leaves the job as it would have been.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use burrow_watchdog::config::Source;
use burrow_watchdog::hold::Condition;
use burrow_watchdog::ladder::run;
use burrow_watchdog::preflight::{Look, TRUNCATED};
use burrow_watchdog::watch::sid;
use burrow_watchdog::world::{Readers, Real, World};
use burrow_watchdog::{GRACE, MIN, START};
use common::{Fake, H, Machine, T, named};
use serde_json::{Value, json};

const HEADING: &str = "Preflight snapshot (read-only host observations";

/// The machine with burrow-units as a source too, its kick its handler's:
/// its watch file.
fn with_units(m: &mut Machine) -> PathBuf {
    let file = m._dir.path().join("units.json");
    m.cfg.sources.insert(
        "units".into(),
        Source {
            file: file.clone(),
            about: "burrow-units".into(),
            look: "`systemctl status UNIT` says why.".into(),
            kick: Some("units".into()),
            stale: None,
        },
    );
    file
}

/// A unit burrow-units has had failed for three hours, past its grace.
fn failed(unit: &str) -> Value {
    json!({format!("unit:{unit}"): named(
        &format!("The unit {unit} failed"),
        "failed (exit-code)",
        T - 3.0 * H,
        T - MIN,
    )})
}

/// The stall of foo.service's failure.
fn foo() -> String {
    sid("units", "unit:foo.service", T - 3.0 * H)
}

/// systemctl show's lines for a unit standing so.
fn shows(active: &str, sub: &str, result: &str) -> String {
    format!(
        "LoadState=loaded\nActiveState={active}\nSubState={sub}\nResult={result}\n\
         ExecMainCode=1\nExecMainStatus=3\nNRestarts=2\n"
    )
}

/// The task each job was started with.
fn tasks(m: &Machine) -> Vec<String> {
    m.runs()
        .iter()
        .map(|run| run.last().unwrap().clone())
        .collect()
}

// A failed unit systemd shows running again by the time its job would
// start: no job, so no tokens. Its source is kicked so its watch file
// catches up, and it's looked at again a grace later, when it has cleared.
#[test]
fn a_recovered_unit_costs_a_kick_not_a_job() {
    let mut m = Machine::new();
    let units = with_units(&mut m);
    m.write(&units, failed("foo.service"), T);
    m.looks(
        &Look::Unit("foo.service"),
        &shows("active", "running", "success"),
    );
    let (wake, stalls) = m.run(T);
    assert!(m.runs().is_empty(), "{:?}", m.runs());
    assert_eq!(m.kicks(), ["units"]);
    assert_eq!(wake, Some(T + GRACE));
    let st = &stalls[&foo()];
    assert_eq!((st.kicked, st.job.as_deref()), (Some(T), None));
    assert_eq!(m.looked(), ["systemctl show foo.service"]);

    // Within its grace, nothing more: not looked at, not kicked again.
    m.run(T + MIN);
    assert!(m.runs().is_empty() && m.kicks().len() == 1);
    assert_eq!(m.looked().len(), 1);

    // Its source has seen it: the stall is over.
    m.write(&units, json!({}), T + 2.0 * MIN);
    let (_, stalls) = m.run(T + GRACE);
    assert!(stalls.is_empty() && m.runs().is_empty(), "{stalls:?}");
}

// Two recovered units share their source's one kick in a pass.
#[test]
fn recovered_units_share_their_sources_kick() {
    let mut m = Machine::new();
    let units = with_units(&mut m);
    let mut items = failed("foo.service");
    items
        .as_object_mut()
        .unwrap()
        .extend(failed("bar.service").as_object().unwrap().clone());
    m.write(&units, items, T);
    for unit in ["foo.service", "bar.service"] {
        m.looks(&Look::Unit(unit), &shows("inactive", "dead", "success"));
    }
    let (wake, stalls) = m.run(T);
    assert!(m.runs().is_empty());
    assert_eq!(m.kicks(), ["units"]);
    assert_eq!(wake, Some(T + GRACE));
    assert!(stalls.values().all(|st| st.kicked == Some(T)), "{stalls:?}");
}

// A unit its source still has failed a grace after systemd showed it
// recovered goes to its job as any stall does: the zero-token step is its
// kick, taken once, and the job is told what systemd says now.
#[test]
fn a_unit_still_listed_after_its_kick_goes_to_its_job() {
    let mut m = Machine::new();
    let units = with_units(&mut m);
    m.write(&units, failed("foo.service"), T);
    m.looks(
        &Look::Unit("foo.service"),
        &shows("active", "running", "success"),
    );
    m.run(T);
    m.write(&units, failed("foo.service"), T + GRACE);
    let (wake, stalls) = m.run(T + GRACE);
    let [task] = &tasks(&m)[..] else {
        panic!("{:?}", m.runs())
    };
    assert!(
        task.contains("ActiveState=active SubState=running"),
        "{task}"
    );
    assert_eq!(m.kicks(), ["units"]);
    let st = &stalls[&foo()];
    assert_eq!(st.job.as_deref(), Some("job-1"));
    assert_eq!(wake, Some(T + GRACE + START));
}

// A unit still failed goes to its job, whose task ends with what systemd
// and the unit's journal said, read once each, and proj's status.
#[test]
fn a_failed_unit_s_job_is_told_what_systemd_and_its_journal_say() {
    let mut m = Machine::new();
    let units = with_units(&mut m);
    m.write(&units, failed("foo.service"), T);
    m.looks(
        &Look::Unit("foo.service"),
        &shows("failed", "failed", "exit-code"),
    );
    m.looks(
        &Look::Journal("foo.service"),
        "2026-12-10T10:00:00-0800 box foo[7]: can't open /etc/foo.conf\n",
    );
    m.looks(&Look::Status, "pipeline: jobs\nhomelab-3 running\n");
    let (_, stalls) = m.run(T);
    let [task] = &tasks(&m)[..] else {
        panic!("{:?}", m.runs())
    };
    let at = task.find(HEADING).expect("a preflight section");
    assert!(
        task[..at].ends_with("don't tell Sam yourself.\n\n"),
        "{task}"
    );
    for want in [
        "ActiveState=failed SubState=failed Result=exit-code ExecMainCode=1 ExecMainStatus=3 NRestarts=2",
        "    | 2026-12-10T10:00:00-0800 box foo[7]: can't open /etc/foo.conf\n",
        "proj _host-view status 10:\n    | pipeline: jobs\n    | homelab-3 running\n",
    ] {
        assert!(task[at..].contains(want), "{want:?}\n{task}");
    }
    assert!(m.kicks().is_empty());
    assert_eq!(stalls[&foo()].job.as_deref(), Some("job-1"));
    assert_eq!(
        m.looked(),
        [
            "systemctl show foo.service",
            "proj probe journal foo.service (its last 30 lines)",
            "proj _host-view status 10",
        ]
    );
}

// Nothing can be read: the job starts as it would have with no preflight,
// its task word for word what it was, and its key the same.
#[test]
fn an_unread_preflight_leaves_the_job_as_it_was() {
    let mut m = Machine::new();
    let units = with_units(&mut m);
    m.write(&units, failed("foo.service"), T);
    let (_, stalls) = m.run(T);
    let runs = m.runs();
    let [job] = &runs[..] else { panic!("{runs:?}") };
    let st = &stalls[&foo()];
    assert_eq!(st.job.as_deref(), Some("job-1"));
    assert_eq!(st.kicked, None);
    let task = job.last().unwrap();
    assert!(!task.contains(HEADING), "{task}");
    assert!(task.ends_with("don't tell Sam yourself."), "{task}");
    assert_eq!(job[12], burrow_watchdog::ladder::job_key(&m.cfg, &[st]));
}

// A proj job past its deadline: its job is told how proj says it stands,
// the last lines of its log, capped, and proj's status.
#[test]
fn a_proj_stall_s_job_is_told_its_state_and_log() {
    let m = Machine::new();
    m.write(
        &m.line,
        json!({"homelab-9": named("proj job homelab-9", "turn 2 is running", T - 3.0 * H, T - MIN)}),
        T,
    );
    let log: String = (1..=50).map(|n| format!("step {n}\n")).collect();
    m.looks(&Look::JobState("homelab-9"), "running\n");
    m.looks(&Look::JobLog("homelab-9"), &log);
    m.looks(&Look::Status, "pipeline: jobs\nhomelab-9 running\n");
    m.run(T);
    let [task] = &tasks(&m)[..] else {
        panic!("{:?}", m.runs())
    };
    let section = &task[task.find(HEADING).expect("a preflight section")..];
    for want in [
        "- proj homelab-9: proj job homelab-9\n",
        "  proj _host-view state homelab-9:\n    | running\n",
        "  proj _host-view log homelab-9 (its last 30 lines):\n",
        "    | step 50\n",
        "    | step 21\n",
        TRUNCATED,
        "proj _host-view status 10:\n    | pipeline: jobs\n",
    ] {
        assert!(section.contains(want), "{want:?}\n{section}");
    }
    assert!(!section.contains("| step 20\n"), "{section}");
}

// A pass that started a job and lost its state takes back the job at work
// under the same key, though what it read for its preflight has changed
// since (a start told otherwise, proj would refuse): one job, never a
// refusal or a second beside it. Once that job has ended, the next is
// started fresh, told what the machine says now.
#[test]
fn a_pass_that_lost_its_job_takes_it_back_whatever_it_read() {
    let mut m = Machine::new();
    let units = with_units(&mut m);
    m.write(&units, failed("foo.service"), T);
    m.looks(
        &Look::Unit("foo.service"),
        &shows("failed", "failed", "exit-code"),
    );
    m.looks(&Look::Journal("foo.service"), "first try\n");
    m.run(T);
    m.state_of("job-1", "running");
    fs::remove_file(m.cfg.state_dir.join("state.json")).unwrap();
    m.looks(&Look::Journal("foo.service"), "second try\n");
    let (_, stalls) = m.run(T + MIN);
    assert_eq!(m.runs().len(), 1, "{:?}", m.runs());
    let st = &stalls[&foo()];
    assert_eq!(
        (st.job.as_deref(), st.handed, st.tried),
        (Some("job-1"), Some(T + MIN), None)
    );

    m.state_of("job-1", "done");
    fs::remove_file(m.cfg.state_dir.join("state.json")).unwrap();
    m.run(T + 2.0 * MIN);
    let tasks = tasks(&m);
    let [first, again] = &tasks[..] else {
        panic!("{tasks:?}")
    };
    assert!(first.contains("| first try") && again.contains("| second try"));
}

/// Every reader `program`, each read given `read_for`, the run `reads_for`.
fn readers(program: &Path, read_for: Duration, reads_for: Duration) -> Readers {
    Readers {
        gh: program.into(),
        systemctl: program.into(),
        nixos_version: program.into(),
        read_for,
        reads_for,
    }
}

/// The machine's looks, and everything else the test machine's.
struct Looks<'a> {
    fake: &'a Fake,
    real: Real<'a>,
}

impl World for Looks<'_> {
    fn proj(&self, args: &[&str]) -> (bool, String) {
        self.fake.proj(args)
    }
    fn kick(&self, path: &str) {
        self.fake.kick(path);
    }
    fn notify(&self, args: &[&str]) -> Option<i32> {
        self.fake.notify(args)
    }
    fn reading(&self, on: &Condition) -> Option<String> {
        self.fake.reading(on)
    }
    fn look(&self, at: &Look) -> Option<String> {
        self.real.look(at)
    }
}

// The machine's looks run what's there, each in its time: systemctl,
// journalctl and proj that hang are unread within their bound, so the pass
// goes on and the job starts as it would have; ones that answer are shown.
#[test]
fn the_machine_s_looks_are_bounded_and_degrade_to_none() {
    let mut m = Machine::new();
    let units = with_units(&mut m);
    m.write(&units, failed("foo.service"), T);
    let hang = m._dir.path().join("hang");
    burrow_test::executable(&hang, "#!/bin/sh\nsleep 5\n");
    m.cfg.proj = hang.clone();
    let world = Looks {
        fake: &m.world,
        real: Real::with(
            &m.cfg,
            readers(&hang, Duration::from_millis(300), Duration::from_secs(30)),
        ),
    };
    let at = Instant::now();
    run(&m.cfg, &world, T).unwrap();
    assert!(at.elapsed() < Duration::from_secs(3), "{:?}", at.elapsed());
    let [task] = &tasks(&m)[..] else {
        panic!("{:?}", m.runs())
    };
    assert!(!task.contains(HEADING), "{task}");

    // A reader that answers: what it was asked, and what it printed.
    let echo = m._dir.path().join("echo");
    burrow_test::executable(&echo, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n");
    let mut cfg = m.cfg.clone();
    cfg.proj = echo.clone();
    let real = Real::with(
        &cfg,
        readers(&echo, Duration::from_secs(3), Duration::from_secs(3)),
    );
    let said = real.look(&Look::Unit("foo.service")).unwrap();
    assert_eq!(
        said.lines().collect::<Vec<_>>(),
        [
            "show",
            "--property=LoadState",
            "--property=ActiveState",
            "--property=SubState",
            "--property=Result",
            "--property=ExecMainCode",
            "--property=ExecMainStatus",
            "--property=NRestarts",
            "--",
            "foo.service",
        ]
    );
    let said = real.look(&Look::Journal("foo.service")).unwrap();
    assert_eq!(
        said.lines().collect::<Vec<_>>(),
        ["probe", "journal", "foo.service", "-1h", "now"]
    );
    let said = real.look(&Look::JobState("homelab-9")).unwrap();
    assert_eq!(
        said.lines().collect::<Vec<_>>(),
        ["_host-view", "state", "homelab-9"]
    );
    let said = real.look(&Look::JobLog("homelab-9")).unwrap();
    assert_eq!(
        said.lines().collect::<Vec<_>>(),
        ["_host-view", "log", "homelab-9"]
    );
    let said = real.look(&Look::Status).unwrap();
    assert_eq!(
        said.lines().collect::<Vec<_>>(),
        ["_host-view", "status", "10"]
    );
    // A reader that fails (such as proj probe rejecting an un-allowlisted unit) is unread.
    let no = m._dir.path().join("no");
    burrow_test::executable(&no, "#!/bin/sh\necho nope\nexit 1\n");
    cfg.proj = no.clone();
    let real = Real::with(
        &cfg,
        readers(&no, Duration::from_secs(3), Duration::from_secs(3)),
    );
    assert_eq!(real.look(&Look::Unit("foo.service")), None);
    assert_eq!(real.look(&Look::Journal("unallowed.service")), None);
}

// Secrets returned by any preflight look (including status on autoland-only
// batches) are redacted before reaching `proj run`'s argv or stored start.
#[test]
fn secrets_never_reach_proj_run_argv_or_start() {
    let journal_secret = "ghp_1234567890abcdefghij123456";
    let status_secret = "ghp_9876543210fedcba9876543210";

    // Case A: failed unit + journal + status secrets.
    let mut m = Machine::new();
    let units = with_units(&mut m);
    m.write(&units, failed("foo.service"), T);
    m.looks(
        &Look::Unit("foo.service"),
        &shows("failed", "failed", "exit-code"),
    );
    m.looks(
        &Look::Journal("foo.service"),
        &format!("12:01 box foo[7]: Authorization: Bearer {journal_secret}\n"),
    );
    m.looks(
        &Look::Status,
        &format!("token={status_secret}\nhomelab-3 running\n"),
    );
    m.run(T);
    let [task] = &tasks(&m)[..] else {
        panic!("{:?}", m.runs())
    };
    assert!(!task.contains(journal_secret), "{task}");
    assert!(!task.contains(status_secret), "{task}");
    assert!(task.contains("[redacted]"), "{task}");

    // Case B: autoland-only stall batch still carries Status through redaction.
    let auto = Machine::new();
    let items = json!({"sam/r#7": named("PR #7", "waiting for CI", T - 3.0 * H, T - MIN)});
    auto.write(&auto.steward, items, T);
    auto.looks(
        &Look::Status,
        &format!("Authorization: Bearer {status_secret}\nsam-1 running\n"),
    );
    auto.run(T);
    let [auto_task] = &tasks(&auto)[..] else {
        panic!("{:?}", auto.runs())
    };
    assert!(!auto_task.contains(status_secret), "{auto_task}");
    assert!(auto_task.contains("[redacted]"), "{auto_task}");
}
