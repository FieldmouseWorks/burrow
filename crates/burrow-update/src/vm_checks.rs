//! The VM tests, under KVM, on exactly this tree.
//!
//! A test that fails is run once more on the same tree. If it passes then,
//! it's flaky: the update goes ahead, and a Claude job is told to make the
//! test reliable (the owner hears about it until it has passed first time
//! three runs in a row). If it fails again, it's run on main as it was
//! before the updates. Passing there means the updates broke it, and they
//! wait for a fix. Failing there too means main's test is broken, which
//! isn't the updates' fault: they still wait, unless they take away a
//! serious known vulnerability from what runs now (CVSS 7+, per vulnix).
//! Those go live without the test, under the same dead man's switch and
//! health check as everything else.
//!
//! A VM test that main moves on under (follow.rs) counts for nothing: the
//! run starts over from the new main, with the bump it was testing
//! (kept.rs). A test whose derivation the memo has a result for isn't built
//! again, whichever tree asks (memo.rs): a remembered failure isn't tried
//! again blindly, nor counted as flaky. One that was killed, or lost
//! `nix-daemon`, ends the run with nothing kept of it, and the next run
//! tests it again.
//!
//! Each test's first go (and its second, when it fails) runs [`AT_ONCE`]
//! at a time, each on a lane of the run's clock (limit.rs), in the order
//! they're named, until one doesn't pass: from there they run one at a
//! time, as each failure's verdict is worked out (main's own test, a job)
//! before the next test starts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use serde_json::Value;

use crate::check::{Check, run_check};
use crate::dispatch::{age, open, settled};
use crate::follow::still_main;
use crate::limit::Clock;
use crate::memo::{Memo, Verdict, clean};
use crate::run::{End, Run, Step, dispatched};
use crate::{Broke, Config};

/// How many VM tests a run has going at once: one a heavy slot, as many as
/// a machine has by default. A machine with fewer has the rest wait in
/// heavy's line, ahead of other work.
const AT_ONCE: usize = 2;

/// How serious a known vulnerability is before taking it away lets an
/// update go live without a VM test main fails too: CVSS v3 7.0 and up.
const SERIOUS: f64 = 7.0;

/// How long a VM test fails before the owner hears that updates are stuck.
const STUCK: i64 = 86_400;

/// How many runs in a row a flaky test passes first time before it's
/// counted as fixed.
const STEADY: u32 = 3;

impl Run<'_> {
    pub(crate) fn vm_tests(&mut self) -> Step {
        let cfg = self.cfg;
        let logs = cfg.state.join("logs");
        let head = self.git(&["rev-parse", "HEAD"])?;
        let covered = self.covered_by_train(&head);
        let mut first = self.first_goes(&head, &covered)?.into_iter();
        for c in self.checks.clone() {
            let log = logs.join(format!("check-{c}.log"));
            let r = match first.next().flatten() {
                Some(r) => r?,
                None => {
                    self.testing(|t, clock| t.run_one_check(clock, &c, &head, &log, &covered))?
                }
            };
            let key = format!("check-{c}");
            if r == Verdict::Pass {
                settled(cfg, &key, &format!("The VM test {c} passes again."));
                continue;
            }

            // It fails every time. The updates' fault, or main's?
            let base = if head == self.main {
                Verdict::Fail
            } else if let Some(base) = self.memo.result_of(&c, &self.main) {
                base
            } else {
                let on_main = logs.join(format!("check-{c}-main.log"));
                let main = self.main.clone();
                let said = self.testing(|t, clock| t.test(clock, &c, &main, &on_main))?;
                let base = verdict(said.passed);
                self.tests().remember(&c, &said, base, &on_main)?;
                self.memo.record(&c, &self.main, base)?;
                base
            };
            let mut ended = None;
            if base == Verdict::Fail {
                self.untested.push(c.clone());
                self.dispatch(
                    &key,
                    &format!(
                        "{}: the VM test {c} fails on {} main ({}) itself, not only with the updates. The log is {}; the tree is {} (don't edit there, it's reset every run). Fix main. {}",
                        cfg.update,
                        cfg.origin,
                        self.main,
                        log.display(),
                        cfg.work.display(),
                        self.rules
                    ),
                );
            } else {
                let what = self.what()?;
                ended = Some(
                    self.verdict(&format!("VM test {c} fails with {what} and passes on main")),
                );
                // The inputs on top of main: the same test failing with the
                // same ones is the same job.
                let of: Vec<String> = self
                    .inputs
                    .iter()
                    .filter(|i| self.changed && !self.failed.contains(i))
                    .cloned()
                    .collect();
                self.dispatch_of(
                    &key,
                    &of,
                    &format!(
                        "{}: the VM test {c} fails with these updates on top of main: {what}. It passes on main, so the updates break it. The log is {}; the tree is {} at {head} (don't edit there, it's reset every run). Make the updates pass it. {}",
                        cfg.update,
                        log.display(),
                        cfg.work.display(),
                        self.rules
                    ),
                );
            }
            if age(cfg, &key) > STUCK {
                let what = self.what()?;
                open(
                    cfg,
                    &key,
                    &format!("Updates stuck: VM test {c} fails"),
                    &format!(
                        "For a day now {} can't get the VM test {c} to pass ({what}), so updates that don't fix a serious vulnerability aren't deployed. Claude jobs have tried; see `proj status` on {}.",
                        cfg.update, cfg.host
                    ),
                );
            }
            if let Some(ended) = ended {
                return Err(ended);
            }
        }
        if self.untested.is_empty() {
            return Ok(());
        }
        self.check_untested_vulns()
    }

    /// Ask `cn gate-reuse covers` which un-memoized checks are already
    /// attested on `head`'s exact tree by the merge train. Skipped on
    /// `--force`, on local uncommitted-to-main bumps (`self.changed`), and
    /// whenever `covers` is unconfigured.
    fn covered_by_train(&self, head: &str) -> BTreeMap<String, String> {
        if self.memo.force || self.changed || self.cfg.covers.is_none() {
            return BTreeMap::new();
        }
        let pending: Vec<String> = self
            .checks
            .iter()
            .filter(|c| self.memo.result_of(c, head).is_none())
            .cloned()
            .collect();
        if pending.is_empty() {
            return BTreeMap::new();
        }
        let Some(tree) = self.memo.tree(head) else {
            return BTreeMap::new();
        };
        crate::covers::covered(self.cfg, head, &tree, &pending)
    }

    /// What its VM tests read of the run, which the lanes they run on share.
    fn tests(&self) -> Tests<'_> {
        Tests {
            cfg: self.cfg,
            memo: &self.memo,
            main: &self.main,
            rules: &self.rules,
        }
    }

    /// `test` on a lane of the run's clock, which this keeps.
    fn testing<T: Send>(&self, test: impl FnOnce(&Tests<'_>, &Clock) -> T + Send) -> T {
        let tests = self.tests();
        self.limit.keeping(|clock| {
            let _lane = clock.lane();
            test(&tests, clock)
        })
    }

    /// Each VM test's first go on `head`, [`AT_ONCE`] at a time, in the
    /// order they're named, until one doesn't pass or ends the run: what
    /// each came to, and nothing for those it didn't start. Main moving
    /// while they ran, as a lane saw it or as it looks once they're done,
    /// starts the run over ahead of anything else they came to, as it would
    /// have before the next one started had they run one at a time.
    fn first_goes(&self, head: &str, covered: &BTreeMap<String, String>) -> Result<Came, End> {
        let tests = self.tests();
        let checks = &self.checks;
        let logs = self.cfg.state.join("logs");
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let came = Mutex::new(checks.iter().map(|_| None).collect::<Vec<_>>());
        self.limit.keeping(|clock| {
            thread::scope(|s| {
                // Every lane's taken before any starts, so the first to
                // wait for a slot isn't all of them.
                let lanes: Vec<_> = (0..AT_ONCE.min(checks.len()))
                    .map(|_| clock.lane())
                    .collect();
                for lane in lanes {
                    let (tests, logs, next, stop, came) = (&tests, &logs, &next, &stop, &came);
                    s.spawn(move || {
                        let _lane = lane;
                        while !stop.load(Ordering::SeqCst) {
                            let i = next.fetch_add(1, Ordering::SeqCst);
                            let Some(c) = checks.get(i) else { break };
                            let log = logs.join(format!("check-{c}.log"));
                            let r = tests.run_one_check(clock, c, head, &log, covered);
                            if !matches!(r, Ok(Verdict::Pass)) {
                                stop.store(true, Ordering::SeqCst);
                            }
                            came.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(r);
                        }
                    });
                }
            });
        });
        let came = moved_first(came.into_inner().unwrap_or_else(|e| e.into_inner()))?;
        if checks.len() > 1 {
            tests.still_main()?;
        }
        Ok(came)
    }

    fn check_untested_vulns(&mut self) -> Step {
        let cfg = self.cfg;
        let scanned = vulns(cfg, &self.running.current)
            .and_then(|before| Some((before, vulns(cfg, &self.new)?)));
        self.fixes = match scanned {
            Some((before, after)) => before.difference(&after).cloned().collect(),
            None => {
                println!("vulnix couldn't scan both systems; treating it as fixing nothing");
                Vec::new()
            }
        };
        let untested = self.untested.join(" ");
        if self.fixes.is_empty() {
            let what = self.what()?;
            return Err(self.verdict(&format!(
                "VM test {untested} fails on main as well; holding {what} until main passes"
            )));
        }
        println!(
            "main fails {untested}, but this fixes: {}",
            self.fixes.join(", ")
        );
        open(
            cfg,
            "untested",
            "Security updates went live without a passing VM test",
            &format!(
                "The VM test {untested} fails on main itself, and these updates fix serious vulnerabilities in what {} runs:\n{}\nSo they went live without it, under the dead man's switch and the health check. A Claude job is fixing main's test; this closes when an update passes every test again.",
                cfg.host,
                self.fixes.join("\n")
            ),
        );
        Ok(())
    }
}

/// What a run's VM tests read of it ([`Run::tests`]), which the lanes
/// they run on share.
struct Tests<'r> {
    cfg: &'r Config,
    memo: &'r Memo<'r>,
    main: &'r str,
    rules: &'r str,
}

impl Tests<'_> {
    fn run_one_check(
        &self,
        clock: &Clock,
        c: &str,
        head: &str,
        log: &Path,
        covered: &BTreeMap<String, String>,
    ) -> Result<Verdict, End> {
        if let Some(run) = covered.get(c) {
            println!("{c}: covered by train's attested gate ({run}); skipping VM test");
            self.memo.record(c, head, Verdict::Pass)?;
            return Ok(Verdict::Pass);
        }
        if let Some(r) = self.memo.result_of(c, head) {
            return Ok(r);
        }
        let r = self.twice(clock, c, head, log)?;
        self.memo.record(c, head, r)?;
        Ok(r)
    }

    /// The VM test `c` on `commit`'s tree, while main is still the run's:
    /// it looks before it waits for a slot, once it has one (`run_check`),
    /// and again when the test fails. A test that failed while main moved,
    /// before it started or as it ran, is no failure: the run starts over.
    /// A `nix-daemon` disconnect or a kill ends the run without blaming the
    /// tree or filing a flaky test, and nothing is kept of it: the run says
    /// so as it ends, not the lane it ran on.
    fn test(&self, clock: &Clock, c: &str, commit: &str, log: &Path) -> Result<Said, End> {
        self.still_main()?;
        let tested = run_check(self.cfg, clock, self.memo, c, commit, self.main, log);
        let (passed, remembered) = match tested.check {
            Check::Pass => (true, false),
            Check::Remembered(v) => (v == Verdict::Pass, true),
            Check::Fail => {
                self.still_main()?;
                (false, false)
            }
            Check::DaemonLost => {
                self.still_main()?;
                return Err(End::Interrupted("nix-daemon disconnected".into()));
            }
            Check::Killed => {
                self.still_main()?;
                return Err(End::Interrupted(format!(
                    "the VM test {c} was killed; nothing is kept of it, and the next run tests it again"
                )));
            }
        };
        Ok(Said {
            passed,
            remembered,
            drv: tested.drv,
        })
    }

    /// That the VM test `c` went `result` for the derivation it `said`,
    /// with what it said in `log`, when it ran rather than came from the
    /// memo.
    fn remember(&self, c: &str, said: &Said, result: Verdict, log: &Path) -> Result<(), Broke> {
        match &said.drv {
            Some(drv) if !said.remembered => self.memo.record_drv(c, drv, result, log),
            _ => Ok(()),
        }
    }

    /// The VM test `c` on `head`'s tree, and once more when it fails: a
    /// pass the second time is a flaky test, and a job's to make reliable.
    /// A result the memo has for its derivation is that result, run neither
    /// once nor twice. `log` is what the run that counts said.
    fn twice(&self, clock: &Clock, c: &str, head: &str, log: &Path) -> Result<Verdict, End> {
        let cfg = self.cfg;
        let logs = cfg.state.join("logs");
        let flaky = format!("flaky-{c}");
        let first = self.test(clock, c, head, log)?;
        if first.remembered {
            return Ok(verdict(first.passed));
        }
        if first.passed {
            self.remember(c, &first, Verdict::Pass, log)?;
            if clean(cfg, c, true)? >= STEADY {
                settled(
                    cfg,
                    &flaky,
                    &format!("The VM test {c} has passed first time three runs in a row."),
                );
            }
            return Ok(Verdict::Pass);
        }
        let again = logs.join(format!("check-{c}.log.again"));
        let second = self.test(clock, c, head, &again)?;
        if !second.passed {
            moved(&again, log)?;
            self.remember(c, &first, Verdict::Fail, log)?;
            return Ok(Verdict::Fail);
        }
        self.remember(c, &first, Verdict::Pass, log)?;
        let first_log = logs.join(format!("{flaky}.log"));
        moved(log, &first_log)?;
        moved(&again, log)?;
        clean(cfg, c, false)?;
        self.dispatch(
            &flaky,
            &format!(
                "{}: the VM test {c} is flaky: on {head} it failed once (log: {}) and passed when run again ({}). A flaky test holds back security updates, so find the cause and fix it, in the test or in what it tests; a retry or a longer timeout isn't a fix unless the cause really is time. {}",
                cfg.update,
                first_log.display(),
                log.display(),
                self.rules
            ),
        );
        open(
            cfg,
            &flaky,
            &format!("VM test {c} is flaky"),
            &format!(
                "The VM test {c} failed and then passed on the same tree, so updates went ahead. A Claude job is finding the cause; this closes once the test passes first time three runs in a row."
            ),
        );
        Ok(Verdict::Pass)
    }

    fn still_main(&self) -> Step {
        still_main(self.cfg, self.main)
    }

    fn dispatch(&self, key: &str, prompt: &str) {
        dispatched(self.cfg, key, &[], prompt);
    }
}

/// What a VM test said: whether it passed, whether that was the memo's
/// result for its derivation (nothing built), and its derivation, when it
/// got that far.
struct Said {
    passed: bool,
    remembered: bool,
    drv: Option<String>,
}

/// What each VM test's first go came to ([`Run::first_goes`]).
type Came = Vec<Option<Result<Verdict, End>>>;

/// `came`, unless a lane saw main move: then that, whatever the lanes
/// before it came to, since none of it counts on a main that's gone.
fn moved_first(mut came: Came) -> Result<Came, End> {
    if let Some(r) = came
        .iter_mut()
        .find(|r| matches!(r, Some(Err(End::Moved(_)))))
        && let Some(Err(moved)) = r.take()
    {
        return Err(moved);
    }
    Ok(came)
}

fn verdict(passed: bool) -> Verdict {
    if passed { Verdict::Pass } else { Verdict::Fail }
}

fn moved(from: &Path, to: &Path) -> Result<(), Broke> {
    fs::rename(from, to).map_err(|e| Broke(format!("{} -> {}: {e}", from.display(), to.display())))
}

/// Serious known vulnerabilities in `system`'s closure, as "CVE package",
/// each once: nothing when vulnix fails or says something that isn't its
/// report, since a scan that didn't happen must never read as "fixed
/// everything". (vulnix exits non-zero when it finds any: what it says is
/// what counts.)
pub(crate) fn vulns(cfg: &Config, system: &str) -> Option<BTreeSet<String>> {
    let out = Command::new(&cfg.tools.vulnix)
        .args(["--closure", "--json", system])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let Value::Array(report) = serde_json::from_slice(&out.stdout).ok()? else {
        return None;
    };
    let mut found = BTreeSet::new();
    for p in &report {
        let pname = match &p["pname"] {
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        for cve in p["affected_by"].as_array()? {
            let cve = cve.as_str()?;
            let score = p["cvssv3_basescore"][cve].as_f64().unwrap_or(0.0);
            if score >= SERIOUS {
                found.insert(format!("{cve} {pname}"));
            }
        }
    }
    Some(found)
}

#[cfg(test)]
#[path = "vm_checks_tests.rs"]
mod tests;
