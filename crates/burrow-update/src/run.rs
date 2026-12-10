//! One run of HOST-update: take origin/main, bump every flake input and
//! Claude Code, build, run the VM tests, put it live with HOST-switch, check
//! the box is still healthy, HOST-confirm, push to main. Anything that
//! breaks goes back by itself and is handed to a Claude job to fix (acting
//! on GitHub as the machine's own App, when it has one); the owner hears
//! about it only if that doesn't work. It also deploys main itself, so a
//! merged PR goes live the same way.
//!
//! It works in its own clone (`work`), never in the operator's checkout, and
//! holds off while a switch is pending or while the box runs changes that
//! aren't on main yet. In a repo whose PRs land through its merge train,
//! what it would push goes up as a PR instead (train.rs), built and
//! VM-tested but never switched to: only main goes live, so a bump is live
//! after it lands, like any other change, and one held for a finding never
//! strands the box. While that PR is open it brings in nothing newer, unless
//! its head is stuck (train.rs says when): then a fresh bump replaces it.
//!
//! Its steps, in order: this file's, to the build; vm_checks.rs, the VM
//! tests; live.rs, live and confirmed; and this file's again, put up. Before
//! each VM test and the switch it looks at main again, and starts over from
//! it when it moved (follow.rs), bringing in the bump it was testing rather
//! than a fresh one (kept.rs).

use std::fs::{self, File};
use std::path::Path;
use std::process::Command;

use burrow_github::Api;
use rustix::fs::{FlockOperation, flock};

use crate::bump::{self, CLAUDE};
use crate::dispatch::{dispatch, open, settled};
use crate::kept;
use crate::limit::Limit;
use crate::memo::Memo;
use crate::running::{self, Already, Running};
use crate::status::{Outcome, epoch, note, when};
use crate::train::{self, Pr, Unlooked, Unput};
use crate::{Broke, Config, VERDICT, is_name, push};

/// How long a run holds off for a system that isn't main's before the
/// owner hears of it.
const HELD_FOR: i64 = 6 * 3600;

/// Why a run stops short: it's said what it did (`note`) and exits so,
/// something it needed broke, or origin's main moved on to this commit
/// under it (follow.rs): it starts over from there, saying nothing of the
/// main it left.
pub(crate) enum End {
    Exit(u8),
    Broke(Broke),
    Moved(String),
    /// It lost `nix-daemon`, or a VM test was killed, which says why: the
    /// run says so as it ends (`once`, never a lane of its VM tests, which
    /// another lane's end may yet beat), exits 1, and says nothing of the
    /// trees.
    Interrupted(String),
}

impl From<Broke> for End {
    fn from(b: Broke) -> End {
        End::Broke(b)
    }
}

pub(crate) type Step = Result<(), End>;

/// [`Run::dispatch_of`], for a run on `cfg`.
pub(crate) fn dispatched(cfg: &Config, key: &str, of: &[String], prompt: &str) {
    if let Some(id) = dispatch(cfg, key, of, prompt) {
        println!("handed to Claude: proj log {id}");
    }
}

/// A run, as it goes: what it found, and what it's done so far.
pub struct Run<'a> {
    pub(crate) cfg: &'a Config,
    /// What it has to work in, which every pass of the run shares.
    pub(crate) limit: &'a Limit,
    pub(crate) api: &'a mut dyn Api,
    pub(crate) memo: Memo<'a>,
    /// The VM tests it runs.
    pub(crate) checks: Vec<String>,
    /// main as it fetched it.
    pub(crate) main: String,
    /// What the machine ran when it began.
    pub(crate) running: Running,
    pub(crate) inputs: Vec<String>,
    /// In a train repo, its open PR's head when that is stuck (and why): a
    /// fresh bump may replace it.
    pub(crate) replacing: Option<(Pr, train::Stuck)>,
    /// Its open PR's number, while it brings in nothing newer for that to
    /// land (main still deploys).
    pub(crate) behind: Option<u64>,
    /// Held while the box runs changes that aren't on main: when the owner
    /// hears of it (status.rs's note).
    pub(crate) off_main: Option<i64>,
    /// Whether this run brings in anything new: not while main isn't live
    /// yet or an open PR of its own waits for the train.
    pub(crate) bumping: bool,
    /// HEAD is a commit of this run's: a bump.
    pub(crate) changed: bool,
    /// When the bump's inputs were fetched: a kept bump's (kept.rs) are
    /// older than the run.
    pub(crate) fetched: Option<i64>,
    /// What it couldn't fetch, and what didn't build.
    pub(crate) unfetched: Vec<String>,
    pub(crate) failed: Vec<String>,
    /// HEAD's system.
    pub(crate) new: String,
    /// It ran already: put up, not switched.
    pub(crate) live: bool,
    /// The VM tests it went live without, and the serious vulnerabilities
    /// it took away that let it.
    pub(crate) untested: Vec<String>,
    pub(crate) fixes: Vec<String>,
    /// Repo-relative pin paths regenerated onto HEAD during this run.
    pub(crate) regenerated_pins: Vec<String>,
    /// Its PR's URL, once it's up.
    pub(crate) url: Option<String>,
    /// What every fix job is told about working on the flake.
    pub(crate) rules: String,
}

/// One run, unless another is going: its exit, with what it did said and
/// kept in status.json. `force` runs the whole loop even when nothing
/// upstream moved, and forgets what failed before.
pub fn run(cfg: &Config, api: &mut dyn Api, force: bool) -> u8 {
    for dir in ["jobs", "logs"] {
        if let Err(e) = fs::create_dir_all(cfg.state.join(dir)) {
            eprintln!("{}: {}: {e}", cfg.update, cfg.state.join(dir).display());
            return 1;
        }
    }
    let held = match File::create(&cfg.lock) {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("{}: {}: {e}", cfg.update, cfg.lock.display());
            return 1;
        }
    };
    if flock(&held, FlockOperation::NonBlockingLockExclusive).is_err() {
        println!("another {} is running", cfg.update);
        return 0;
    }
    let ended = once(cfg, api, force);
    drop(held);
    ended
}

/// One run, which nothing else is: the lock is `run`'s. (In a process of
/// many threads, as the tests are, a child another thread is starting holds
/// a copy of the lock until it execs: a run straight after another can
/// find it held.)
pub(crate) fn once(cfg: &Config, api: &mut dyn Api, force: bool) -> u8 {
    let checks: Vec<String> = match std::env::var("BURROW_UPDATE_CHECKS") {
        Ok(c) if !c.is_empty() => c.split_whitespace().map(String::from).collect(),
        _ => cfg.checks.clone(),
    };
    // Each goes into a flake reference.
    if let Some(c) = checks.iter().find(|c| !is_name(c)) {
        eprintln!("{}: {c}: not a VM test's name", cfg.update);
        return 2;
    }
    let limit = match Limit::begin(cfg) {
        Ok(limit) => limit,
        Err(Broke(why)) => {
            eprintln!("{}: {why}", cfg.update);
            return 1;
        }
    };
    // Each pass afresh: nothing the one before found or did carries over,
    // but what the memo kept of the trees it built and tested, and the
    // time it has left.
    loop {
        let mut r = Run::new(cfg, &limit, &mut *api, force, &checks);
        let ended = r.steps();
        // A bump is kept only for a pass that starts over, or one after a
        // run that was cut short: any other end is done with it.
        if r.changed && !matches!(ended, Err(End::Moved(_) | End::Interrupted(_))) {
            kept::forget(cfg);
        }
        match ended {
            Ok(()) => return 0,
            Err(End::Exit(code)) => return code,
            Err(End::Interrupted(why)) => {
                note(cfg, Outcome::Failed, &why, r.behind, r.off_main);
                return 1;
            }
            Err(End::Moved(to)) => {
                println!("main moved on to {to} under it; starting over from there");
            }
            Err(End::Broke(Broke(why))) => {
                eprintln!("{}: {why}", cfg.update);
                return 1;
            }
        }
    }
}

impl<'a> Run<'a> {
    /// A run as it begins, with nothing found yet.
    fn new(
        cfg: &'a Config,
        limit: &'a Limit,
        api: &'a mut dyn Api,
        force: bool,
        checks: &[String],
    ) -> Run<'a> {
        Run {
            rules: rules(cfg, checks),
            cfg,
            limit,
            api,
            memo: Memo { cfg, force },
            checks: checks.to_vec(),
            main: String::new(),
            running: Running {
                current: String::new(),
                rev: None,
            },
            inputs: Vec::new(),
            replacing: None,
            behind: None,
            off_main: None,
            bumping: false,
            changed: false,
            fetched: None,
            unfetched: Vec::new(),
            failed: Vec::new(),
            new: String::new(),
            live: false,
            untested: Vec::new(),
            fixes: Vec::new(),
            regenerated_pins: Vec::new(),
            url: None,
        }
    }
}

/// What every fix job is told about working on the flake.
fn rules(cfg: &Config, checks: &[String]) -> String {
    let to_main = if cfg.train.is_some() {
        "commit, push it to a branch of your own and open a PR against main, which the steward settles and the merge train lands (nothing else may move main)"
    } else {
        "commit and push to main"
    };
    let checks: Vec<String> = checks
        .iter()
        .map(|c| format!(".#checks.{}.{c}", cfg.system))
        .collect();
    let flake = cfg.flake.display();
    format!(
        "Work in your own worktree (git -C {flake} worktree add \"$PROJ_SCRATCH/fix\" origin/main), never in {flake} itself: that checkout is the operator's. When the toplevel builds and `nix build -L {}` passes there, {to_main}; {} deploys main on its next run, with the dead man's switch. If the right answer is to wait for upstream, say so and change nothing. If it needs {}, say exactly what.",
        checks.join(" "),
        cfg.update,
        cfg.owner
    )
}

impl Run<'_> {
    fn steps(&mut self) -> Step {
        self.begin()?;
        self.bump()?;
        self.activation_failed()?;
        self.build()?;
        self.regenerate_pins()?;
        self.keep()?;
        self.activation_failed()?;
        self.replaces()?;
        self.already()?;
        self.vm_tests()?;
        self.amend()?;
        self.go_live()?;
        self.put_up()
    }

    /// A main or bump whose tree already failed activation and reverted
    /// isn't tried again until main or an input it was built from changes
    /// (or `--force` forgets what failed before).
    fn activation_failed(&self) -> Step {
        if self.changed && self.cfg.train.is_some() {
            return Ok(());
        }
        if !self.memo.activation_failed(&self.main) {
            return Ok(());
        }
        self.still_main()?;
        let what = self.what()?;
        Err(self.verdict(&format!(
            "{what} already failed activation; waiting for main or an input to change"
        )))
    }

    /// Says what the run did, and ends it: 1 when it failed, 0 otherwise.
    pub(crate) fn end(&self, outcome: Outcome, message: &str) -> End {
        note(self.cfg, outcome, message, self.behind, self.off_main);
        End::Exit(if outcome == Outcome::Failed { 1 } else { 0 })
    }

    /// Says a VM test or activation failed the run's trees, which the memo
    /// keeps, and ends it with [`VERDICT`].
    pub(crate) fn verdict(&self, message: &str) -> End {
        note(
            self.cfg,
            Outcome::Failed,
            message,
            self.behind,
            self.off_main,
        );
        End::Exit(VERDICT)
    }

    pub(crate) fn git(&self, args: &[&str]) -> Result<String, Broke> {
        self.cfg.git(args).map_err(Broke)
    }

    /// What HEAD brings, as the run says it: what moved since main, or
    /// main itself, when that's what HEAD is (a merged PR to put live).
    pub(crate) fn what(&self) -> Result<String, Broke> {
        if self.changed {
            Ok(bump::said(&bump::describe(
                self.cfg,
                &self.inputs,
                &self.main,
            )))
        } else {
            Ok(format!(
                "main {}",
                self.git(&["rev-parse", "--short", "HEAD"])?
            ))
        }
    }

    pub(crate) fn dispatch(&self, key: &str, prompt: &str) {
        self.dispatch_of(key, &[], prompt);
    }

    /// [`dispatch`], for a problem about `of` (the inputs that don't build,
    /// or that a VM test fails with): one job each set while it's at work.
    pub(crate) fn dispatch_of(&self, key: &str, of: &[String], prompt: &str) {
        dispatched(self.cfg, key, of, prompt);
    }

    /// Never fighting a human (a pending switch is someone mid-change), a
    /// clean copy of main, and whether the box runs main, or something main
    /// has since moved past: then it's this run's to update. If it runs
    /// changes that aren't on main, someone is mid-work: it holds. In a
    /// train repo, its PR, when it's open: nothing fresh is brought in (main
    /// still deploys), unless it's stuck on a head of its own (red, or held
    /// by an open finding), which a fresh bump replaces.
    /// That pending switch is only looked for here to save a build: what
    /// holds the switch itself is HOST-switch's `--unless-pending`, under
    /// its lock (live.rs), for one that goes pending while this builds.
    fn begin(&mut self) -> Step {
        let cfg = self.cfg;
        if cfg.switch_state.join("pending").exists() {
            let switch = name(&cfg.tools.switch);
            return Err(self.end(
                Outcome::Held,
                &format!("a {switch} is pending; trying again next run"),
            ));
        }

        if !cfg.work.join(".git").is_dir() {
            let parent = cfg.work.parent().unwrap_or(Path::new("/"));
            let made = Command::new(&cfg.tools.install)
                .args(["-d", "-o", &cfg.user, "-g", &cfg.group])
                .arg(parent)
                .status()
                .is_ok_and(|s| s.success());
            if !made {
                return Err(Broke(format!("{}: couldn't be made", parent.display())).into());
            }
            let cloned = cfg
                .run_as_user("git")
                .args(["clone", "-q", &cfg.origin])
                .arg(&cfg.work)
                .status()
                .is_ok_and(|s| s.success());
            if !cloned {
                return Err(Broke(format!("git clone {}: failed", cfg.origin)).into());
            }
        }
        self.git(&["fetch", "-q", "origin", "main"])?;
        self.git(&["checkout", "-q", "-B", "update", "origin/main"])?;
        self.git(&["reset", "-q", "--hard", "origin/main"])?;
        self.git(&["clean", "-qfdx"])?;
        self.main = self.git(&["rev-parse", "HEAD"])?;

        let current = crate::status::running(cfg);
        let rev = Command::new(cfg.current_system.join("sw/bin/nixos-version"))
            .arg("--configuration-revision")
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim_end_matches('\n')
                    .to_string()
            })
            .unwrap_or_default();
        self.running = Running::parse(&current, &rev).unwrap_or(Running { current, rev: None });
        let run = &self.running;
        let in_sync = run.rev.as_ref().is_some_and(|rev| {
            !rev.ends_with("-dirty")
                && cfg
                    .git_hushed(&["merge-base", "--is-ancestor", rev, &self.main])
                    .is_ok()
        }) || run.current == cfg.recorded("deployed")
            || running::was_main(cfg, run, &self.main)
            || running::same_as_running_in(cfg, Some(self.limit), run);
        if !in_sync {
            let since = cfg.state.join("held-since");
            if !since.exists() {
                let _ = fs::write(&since, format!("{}\n", epoch()));
            }
            let held = cfg.recorded("held-since").parse::<i64>().unwrap_or(epoch());
            if epoch() - held > HELD_FOR {
                open(
                    cfg,
                    "not-on-main",
                    &format!("{} runs changes that aren't on main", cfg.host),
                    &format!(
                        "For over 6 hours {} has been running a system that isn't built from {} main ({}, revision {}), so automatic updates are on hold. Ask the operator to commit and push what it switched to (or to switch back to main).",
                        cfg.host,
                        cfg.origin,
                        run.current,
                        run.rev.as_deref().unwrap_or("unknown")
                    ),
                );
            }
            self.off_main = Some(held + HELD_FOR);
            return Err(self.end(
                Outcome::Held,
                &format!(
                    "{} runs changes that aren't on main; holding (see {} status)",
                    cfg.host, cfg.update
                ),
            ));
        }
        let _ = fs::remove_file(cfg.state.join("held-since"));
        settled(
            cfg,
            "not-on-main",
            &format!("{} is back on main.", cfg.host),
        );

        self.check_train_pr()
    }

    fn check_train_pr(&mut self) -> Step {
        let cfg = self.cfg;
        let Some(t) = &cfg.train else { return Ok(()) };
        // Open, and refreshed in place when it's stuck: first, either way.
        match train::look(cfg, t, self.api) {
            Ok(None) => Ok(()),
            Ok(Some((pr, Some(why)))) => {
                self.replacing = Some((pr, why));
                Ok(())
            }
            Ok(Some((pr, None))) => {
                self.behind = Some(pr.number);
                Ok(())
            }
            Err(Unlooked::Unsaid(why)) => {
                Err(self.end(Outcome::Held, &format!("{why}; trying again next run")))
            }
            Err(Unlooked::Limited(at)) => Err(self.end(
                Outcome::Held,
                &format!(
                    "GitHub's rate limit holds its PR's lookups until {}; trying again then",
                    when(at)
                ),
            )),
            Err(Unlooked::Unbooked(why)) => Err(Broke(why).into()),
        }
    }

    /// What's new upstream: every flake input, and Claude Code's latest
    /// release, except while main isn't live yet (that deploys first) or an
    /// open PR of its own isn't stuck (a new head would take it out of the
    /// train). With nothing new, main running and no force, it's up to date.
    fn bump(&mut self) -> Step {
        let cfg = self.cfg;
        self.inputs = bump::inputs(cfg)?;
        fs::write(cfg.state.join("logs/update.log"), "")
            .map_err(|e| Broke(format!("logs/update.log: {e}")))?;
        let train = cfg.train.is_some();
        let main_first = train
            && self.behind.is_none()
            && !running::main_runs_in(cfg, Some(self.limit), &self.running, &self.main);
        self.bumping = self.behind.is_none() && !main_first;
        if self.bumping {
            let kept = if self.memo.force {
                None
            } else {
                kept::usable(cfg, &self.main)
            };
            let kept = kept.filter(|k| {
                let brought = kept::bring(cfg, k);
                if !brought {
                    kept::forget(cfg);
                }
                brought
            });
            match &kept {
                Some(k) => println!(
                    "bringing in the bump it was testing ({}) rather than what's newest",
                    &k.commit[..7]
                ),
                None => {
                    for i in self.inputs.iter().map(String::as_str).chain([CLAUDE]) {
                        if !bump::update_one(cfg, i) {
                            self.unfetched.push(i.to_string());
                        }
                    }
                }
            }
            self.changed = bump::commit(cfg, &self.inputs);
            self.committed(self.changed)?;
            self.fetched = Some(kept.as_ref().map_or_else(epoch, |k| k.since));
            if kept.is_some() && !self.changed {
                // main has it all already.
                kept::forget(cfg);
            }
        }
        if !self.changed
            && !self.memo.force
            && running::main_runs_in(cfg, Some(self.limit), &self.running, &self.main)
        {
            running::live_at(cfg, &self.main, &self.running.current).map_err(Broke)?;
            return Err(self.end(
                Outcome::Current,
                &format!("up to date{}", self.behind_said()),
            ));
        }
        Ok(())
    }

    /// That a bump which wasn't committed was nothing: pins left in the
    /// clone mean the commit failed, and no system built from them is ever
    /// deployed. `did` is this attempt's own commit, never an earlier one's.
    fn committed(&self, did: bool) -> Result<(), Broke> {
        if did || bump::clean(self.cfg) {
            return Ok(());
        }
        Err(Broke(
            "couldn't commit the bump; the pins stay uncommitted".into(),
        ))
    }

    /// The build. If everything at once doesn't, it takes what does, one
    /// input at a time, so one broken input never holds back another's
    /// security fix.
    fn build(&mut self) -> Step {
        let cfg = self.cfg;
        let logs = cfg.state.join("logs");
        // Riding a PR is gone: only main is ever live. Close what it left.
        settled(
            cfg,
            "build-riding",
            &format!("{} no longer rides its PR.", cfg.update),
        );
        match self.built() {
            running::Build::Ok(new) => self.new = new,
            running::Build::DaemonLost => {
                return Err(End::Interrupted("nix-daemon disconnected".into()));
            }
            running::Build::Stopped => {
                return Err(End::Interrupted(running::STOPPED.into()));
            }
            running::Build::Failed if self.bumping => self.input_by_input()?,
            // Main alone: nothing to fall back to.
            running::Build::Failed => return Err(self.main_broke()),
        }
        if self.failed.is_empty() {
            settled(cfg, "build-inputs", "Cleared by a later run.");
        } else {
            self.dispatch_of(
                "build-inputs",
                &self.failed,
                &format!(
                    "{}: these updates don't build with {}'s flake: {}. The logs are {}/build-<input>.log. Everything else went through without them. Make them build. {}",
                    cfg.update,
                    cfg.host,
                    self.failed.join(" "),
                    logs.display(),
                    self.rules
                ),
            );
        }
        settled(cfg, "build-main", "main builds again.");
        Ok(())
    }

    /// HEAD's system, unless its tree failed to build in the last day.
    fn built(&self) -> running::Build {
        if self.memo.failed_before("build") {
            return running::Build::Failed;
        }
        running::build_checked_in(self.cfg, Some(self.limit))
    }

    /// Everything at once didn't build: each input on its own, on main,
    /// kept when it builds, each fetched afresh (no kept bump: that one
    /// didn't build). Main itself not building is main's to fix.
    fn input_by_input(&mut self) -> Step {
        let cfg = self.cfg;
        kept::forget(cfg);
        self.fetched = Some(epoch());
        let logs = cfg.state.join("logs");
        let all_tree = self.memo.tree("HEAD");
        let all_failed_before = self.memo.failed_before("build");
        if !all_failed_before {
            copy(&logs.join("build.log"), &logs.join("build-all.log"));
        }
        self.git(&["reset", "-q", "--hard", &self.main])?;
        self.unfetched.clear();
        let inputs = self.inputs.clone();
        for i in inputs.iter().map(String::as_str).chain([CLAUDE]) {
            if !bump::update_one(cfg, i) {
                self.unfetched.push(i.to_string());
            }
            if !bump::commit(cfg, &self.inputs) {
                self.committed(false)?;
                continue;
            }
            if all_tree.is_some() && self.memo.tree("HEAD") == all_tree {
                if !all_failed_before {
                    copy(
                        &logs.join("build-all.log"),
                        &logs.join(format!("build-{i}.log")),
                    );
                }
                self.git(&["reset", "-q", "--hard", "HEAD~1"])?;
                self.failed.push(i.to_string());
                continue;
            }
            match self.built() {
                running::Build::Ok(new) => {
                    self.new = new;
                    println!("{i}: builds");
                }
                running::Build::DaemonLost => {
                    return Err(End::Interrupted("nix-daemon disconnected".into()));
                }
                running::Build::Stopped => {
                    return Err(End::Interrupted(running::STOPPED.into()));
                }
                running::Build::Failed => {
                    if !self.memo.failed_before("build") {
                        copy(
                            &logs.join("build.log"),
                            &logs.join(format!("build-{i}.log")),
                        );
                        self.memo.failed("build")?;
                    }
                    self.git(&["reset", "-q", "--hard", "HEAD~1"])?;
                    self.failed.push(i.to_string());
                }
            }
        }
        if !all_failed_before && let Some(tree) = &all_tree {
            self.memo.failed_tree("build", tree)?;
        }
        // What's left is whatever of the bump built; none of it is main
        // itself, with nothing new on it.
        self.changed = self.git(&["rev-parse", "HEAD"])? != self.main;
        match running::build_checked_in(cfg, Some(self.limit)) {
            running::Build::Ok(new) => {
                self.new = new;
                Ok(())
            }
            running::Build::DaemonLost => Err(End::Interrupted("nix-daemon disconnected".into())),
            running::Build::Stopped => Err(End::Interrupted(running::STOPPED.into())),
            running::Build::Failed => Err(self.main_broke()),
        }
    }

    /// Main itself doesn't build: said, handed to a Claude job, and an
    /// issue until it builds again.
    fn main_broke(&mut self) -> End {
        let cfg = self.cfg;
        let logs = cfg.state.join("logs");
        if !self.memo.failed_before("build") {
            // Best effort: a failure to remember only means a rebuild.
            let _ = self.memo.failed("build");
        }
        let e = self.end(Outcome::Failed, "main itself doesn't build");
        self.dispatch(
            "build-main",
            &format!(
                "{}: {} main ({}) doesn't build; the log is {}. Fix it. {}",
                cfg.update,
                cfg.origin,
                self.main,
                logs.join("build.log").display(),
                self.rules
            ),
        );
        open(
            cfg,
            "build-main",
            "main doesn't build",
            &format!(
                "{} can't build {} main ({}). A Claude job is on it; this closes when main builds again.",
                cfg.update, cfg.origin, self.main
            ),
        );
        e
    }

    /// The bump, once it builds whole, kept for a pass after this one
    /// (kept.rs). One short of an input that wouldn't fetch or build isn't:
    /// brought in again, it would say nothing of what it's short of.
    fn keep(&self) -> Step {
        let whole = self.unfetched.is_empty() && self.failed.is_empty();
        if let (true, true, Some(fetched)) = (self.changed, whole, self.fetched) {
            let head = self.git(&["rev-parse", "HEAD"])?;
            kept::keep(self.cfg, &head, &self.main, fetched)?;
        }
        Ok(())
    }

    /// Its stuck PR's head stays, unless a whole fresh bump other than it
    /// replaces it.
    fn replaces(&mut self) -> Step {
        let Some((pr, stuck)) = &self.replacing else {
            return Ok(());
        };
        if !self.changed {
            // Main deploys first; the bump comes on a later run.
            return Ok(());
        }
        let short: Vec<String> = self.unfetched.iter().chain(&self.failed).cloned().collect();
        match train::replaces(self.cfg, pr, &self.main, &short) {
            Ok(()) => Ok(()),
            Err(why) => Err(self.end(
                Outcome::Held,
                &format!(
                    "its PR #{} is {stuck}, and {why}; holding for the Claude jobs on it",
                    pr.number
                ),
            )),
        }
    }

    /// In a train repo a bump is never switched to, so it has no running
    /// system to match: it goes on to the VM tests and up as its PR.
    /// Otherwise, running already, and not on main: what a run before put live (its
    /// PR didn't open, or closed, or the train took it while that run was
    /// testing a newer one, or its push to main was refused), or a bump
    /// that changes only what the checks use. It goes up with what any
    /// other bump has: the switch and the health check it passed when it
    /// went live, and the VM tests, on this tree (which isn't the one that
    /// went live once main moved under it or the checks' inputs did).
    /// Riding, it's what its PR put live, with nothing since that changes
    /// the system: nothing to do until the PR lands. Nothing is switched
    /// either way: the box keeps the system it runs, under an older
    /// commit's stamp.
    fn already(&mut self) -> Step {
        let cfg = self.cfg;
        if cfg.train.is_some() && self.changed {
            return Ok(());
        }
        let already = running::runs_already_in(
            cfg,
            Some(self.limit),
            &self.running,
            &self.new,
            self.changed,
        );
        match already {
            None => Ok(()),
            Some(Already::Up) => {
                self.new = self.running.current.clone();
                self.live = true;
                Ok(())
            }
            Some(Already::Hold) => {
                let what = self.what()?;
                Err(self.end(
                    Outcome::Current,
                    &format!(
                        "{} runs what {what} builds, but {} didn't put it live, so it never had the health check; holding it until main has it",
                        cfg.host, cfg.update
                    ),
                ))
            }
            Some(Already::Current) => {
                running::live_at(cfg, &self.main, &self.running.current).map_err(Broke)?;
                Err(self.end(
                    Outcome::Current,
                    &format!(
                        "nothing new builds; up to date{}{}",
                        self.behind_said(),
                        self.held_back()
                    ),
                ))
            }
        }
    }

    pub(crate) fn behind_said(&self) -> String {
        self.behind
            .map(|n| format!(" (#{n} waits for the train)"))
            .unwrap_or_default()
    }

    pub(crate) fn held_back(&self) -> String {
        if self.failed.is_empty() {
            String::new()
        } else {
            format!(" (held back: {})", self.failed.join(" "))
        }
    }

    /// The commit says what was skipped, before it can go up.
    fn amend(&mut self) -> Step {
        if self.untested.is_empty() || !self.changed {
            return Ok(());
        }
        let what = self.what()?;
        self.git(&[
            "commit",
            "-q",
            "--amend",
            "-m",
            &format!("deps: update {what}"),
            "-m",
            &format!(
                "Pushed by {} without the VM test {}, which fails on main itself, because it fixes:\n{}\n{}{}",
                self.cfg.update,
                self.untested.join(" "),
                self.fixes.join("\n"),
                if self.cfg.train.is_some() {
                    "It built; it goes live after it lands."
                } else {
                    "It built and stayed healthy live."
                },
                crate::pins::regenerated_line(&self.regenerated_pins)
                    .map_or_else(String::new, |line| format!("\n\n{line}"))
            ),
        ])?;
        Ok(())
    }

    /// Put up, and the operator's checkout brought along when it isn't
    /// mid-work. (The running system keeps the old commit as its revision;
    /// `deployed` is how the next run knows it's this one.)
    fn put_up(&mut self) -> Step {
        let cfg = self.cfg;
        if self.changed && cfg.train.is_some() {
            return self.propose();
        }
        fs::write(cfg.state.join("deployed"), format!("{}\n", self.new))
            .map_err(|e| Broke(format!("deployed: {e}")))?;
        // What went live, in words: pushing can rebase it onto what hasn't.
        let went = self.what()?;
        if cfg.train.is_some() {
            // Main itself, put live: nothing to put up.
            let head = self.git(&["rev-parse", "HEAD"])?;
            fs::write(cfg.state.join("deployed-main"), format!("{head}\n"))
                .map_err(|e| Broke(format!("deployed-main: {e}")))?;
        } else if let Err(why) = push::push_main_in(cfg, Some(self.limit)) {
            println!("{why}");
        }
        self.bring_operator_along();
        let through = running::live_through(cfg, &self.main);
        running::live_at(cfg, &through, &self.new).map_err(Broke)?;
        let message = format!(
            "{}live and confirmed: {went}{}{}{}",
            if self.live { "already " } else { "" },
            self.behind_said(),
            self.url
                .as_ref()
                .map(|u| format!(" (up as {u})"))
                .unwrap_or_default(),
            self.held_back()
        );
        note(cfg, Outcome::Ok, &message, self.behind, None);
        if let Some(boot) = &cfg.tools.boot {
            let queued = Command::new(boot)
                .arg("status")
                .output()
                .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("trial queued: /"));
            if queued {
                println!(
                    "the new kernel boots once at the next trial window ({} trial)",
                    name(boot)
                );
            }
        }
        Ok(())
    }

    /// In a train repo, a bump that built and passed the VM tests goes up as
    /// its PR (a fresh head on the stuck one) and nowhere else: the box
    /// keeps running main, and the bump goes live after the train lands it,
    /// as main.
    fn propose(&mut self) -> Step {
        let cfg = self.cfg;
        let Some(t) = &cfg.train else { return Ok(()) };
        let went = self.what()?;
        let put = match &self.replacing {
            Some((pr, _)) => train::replace(cfg, t, self.api, pr),
            None => train::propose(cfg, t, self.api).map_err(Unput::Held),
        };
        match put {
            Ok(url) => self.url = Some(url),
            // No run is booked for when GitHub's rate limit lifts: broken.
            Err(Unput::Unbooked(why)) => return Err(Broke(why).into()),
            Err(Unput::Held(why)) => {
                eprintln!("{why}");
                return Err(self.end(
                    Outcome::Held,
                    &format!(
                        "{went} built and passed, but its PR didn't go up; the next run tries again"
                    ),
                ));
            }
        }
        let message = format!(
            "tested, not live (it goes live after it lands): {went} (up as {}){}",
            self.url.as_deref().unwrap_or(""),
            self.held_back()
        );
        note(cfg, Outcome::Ok, &message, self.behind, None);
        Ok(())
    }

    /// The operator's checkout, pulled up to main when it's on main with
    /// nothing changed.
    fn bring_operator_along(&self) {
        let cfg = self.cfg;
        let git = |args: &[&str]| {
            cfg.run_as_user("git")
                .arg("-C")
                .arg(&cfg.flake)
                .args(args)
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
        };
        let on_main = git(&["branch", "--show-current"])
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim_end() == "main");
        if on_main && git(&["diff", "--quiet", "HEAD"]).is_some() {
            let _ = cfg
                .run_as_user("git")
                .arg("-C")
                .arg(&cfg.flake)
                .args(["pull", "-q", "--ff-only", "origin", "main"])
                .status();
        }
    }
}

/// A program's name, as a run says it.
pub(crate) fn name(path: &Path) -> String {
    crate::status::name(path)
}

fn copy(from: &Path, to: &Path) {
    if let Err(e) = fs::copy(from, to) {
        eprintln!("{}: {e}", to.display());
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
