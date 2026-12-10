//! renovate-sweep: Renovate PRs that can't merge themselves get a Claude.
//!
//! Renovate merges its own PRs once CI is green. The ones it can't (CI red,
//! or a major version, which needs a verdict first) would otherwise sit
//! there. This hands a repo's stuck PRs to one Claude job in that project,
//! which fixes them on their branches so they can merge. Once per PR head,
//! so a fix that's pushed gets a fresh look only if it's still stuck. The
//! autoland steward's own status (`settled`) doesn't count as a check. With
//! the machine's own App, it and its jobs act on GitHub as that App. A PR
//! the steward is kept off (`held`: its hold and owner labels) the sweep
//! leaves alone too.
//!
//! The job's verdict on a major: ok when it can merge as it is, held when
//! it shouldn't (its comment says why). The job ends that comment with a
//! marker naming the head it cleared and the base it was cleared for,
//! sealed, `<!-- major-verdict: ok|held SHA on BASE MAC -->`, and labels the
//! PR major-ok or major-held for people to see. The sweep seals both verdicts
//! on the head and base it hands a major over on (seal.rs) and puts the
//! markers in the task, as the steward gives a judge its seals: the job runs
//! nothing of the sweep's, whose state its sandbox needn't see, and can
//! seal no head it wasn't handed. A verdict counts only for the
//! head and base it names, only from our own login and only with its seal,
//! so a job still finishing on an older head, a push since, a PR retargeted
//! since, someone else's comment or another job quoting a marker can't
//! clear a PR. The autoland steward merges an ok one once its CI is green
//! (the same rule) in the repos it lands, and conaryd in its own
//! (steward.rs). In a repo burrow-landing's record gives conaryd, it counts
//! as covered from the record alone, takes its proofs from its flow
//! configuration, and its markers are Conary's v2 issuances instead
//! (seal/v2.rs), the only form its flow reads: sealed on the PR's revision
//! (its description too) and a generation, and the sweep reads them back as
//! the flow does. The owner gets one notice listing the held ones, as
//! waiting on a decision, and the ok ones in repos nothing lands, each repo
//! once.
//!
//! Security fixes (Renovate's `security` label) merge themselves even when
//! they're majors: none is asked for a verdict or waits for one. A red one
//! is handed over again every day, not once per head: the patch window is
//! short, and a cause outside the repo (a broken runner) can clear without
//! a push. One still open a day after Renovate opened it goes in a notice,
//! whatever is holding it.
//!
//! A repo whose own setting doesn't let its work move (`settings pause`, or
//! not on the allow list: admit.rs) has its security fixes handed over as
//! anywhere else, and nothing else: its other PRs wait, nothing asked of
//! them, till it's allowed.
//!
//! It runs as the user; what it runs, it runs by path (`Config::tools`).

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use conary_github::flow::Revision;
use major::{Major, V2};
use rustix::fs::{FlockOperation, flock};
use serde_json::Value;

use crate::renovate::{complain, say, trimmed};

mod admit;
mod config;
mod job;
pub mod lock_wait;
mod major;
mod pr;
mod request;
mod scan;
mod seal;
mod steward;
mod task;
mod visits;
mod wake;

pub use config::{App, Config, LockWait, Tools};
use lock_wait::ARTIFACTS;
use pr::{Pr, State};
use request::{REQUEST, TITLE};
use steward::Steward;

/// The labels a job puts on a major it read.
pub(crate) const OK: &str = "major-ok";
pub(crate) const HELD: &str = "major-held";
/// How long a security fix may stay open before it's a notice.
const SECURITY_DAY: i64 = 86400;

impl Config {
    pub fn read(path: &Path) -> Result<Config, String> {
        let text = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn github(&self) -> burrow_github::Gh {
        burrow_github::Gh {
            program: Some(self.tools.gh.clone().into_os_string()),
            ..Default::default()
        }
    }

    fn pages(&self, path: &str) -> Option<Vec<Value>> {
        let pages = burrow_github::pages(&mut self.github(), path).ok()?;
        pages.iter().all(Value::is_array).then_some(pages)
    }

    /// The sweep over `only`, or over every repo and the notices: what it
    /// exits with.
    pub fn run(&self, only: Option<&str>) -> u8 {
        let layer = burrow_settings::pipeline::Layer::Jobs;
        if let Err(why) = burrow_settings::pipeline::admit(&self.pipeline, layer) {
            say(&format!("{}: no pass: {why}", self.name));
            return 0;
        }
        match self.sweep(only) {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(Broke(why)) => {
                complain(&format!("{}: {why}", self.name));
                1
            }
        }
    }

    /// Whether everything it did worked.
    fn sweep(&self, only: Option<&str>) -> Result<bool, Broke> {
        // One sweep at a time, the full one and each repo's alike: each
        // reads the keys only once the one before has kept what it handed
        // over, so no two hand the same head to a job. A job doesn't hold
        // it (Rust opens it close-on-exec).
        let path = self.state.join("sweep.lock");
        let broke = |e: io::Error| Broke(format!("{}: {e}", path.display()));
        fs::create_dir_all(&self.state).map_err(broke)?;
        let lock = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .map_err(broke)?;
        flock(&lock, FlockOperation::LockExclusive).map_err(|e| broke(e.into()))?;
        // Who the jobs post as, whose verdicts are read: the App's bot, or
        // the user's own login. A user can hold the bot's name in GraphQL's
        // spelling, but not the seal. Who Renovate comments as, as REST
        // spells it: its App's bot, SLUG[bot] there, a name no person's can
        // be, or the user's own login when it runs as them.
        let user = || {
            burrow_github::call(&mut self.github(), "GET", "user", None, None)
                .ok()
                .and_then(|r| r.json().ok())
                .and_then(|v| v["login"].as_str().map(str::to_owned))
                .unwrap_or_default()
        };
        let me = match &self.app {
            Some(app) => app.bot.clone(),
            None => user(),
        };
        let renovate = match &self.renovate {
            Some(bot) => bot.clone(),
            None if self.app.is_none() => me.clone(),
            None => user(),
        };
        let who = Who { me, renovate };
        let steward = Steward::read(self.steward.as_deref());
        let mut pass = Pass::default();
        let clones = projects(&self.projects)
            .into_iter()
            .filter_map(|project| {
                let repo = self.origin(&self.projects.join(&project))?;
                Some((project, repo))
            })
            .collect();
        for (project, repo) in visits::visits(clones, &self.owners, only) {
            self.repo(&project, &repo, &who, &steward, &mut pass);
        }
        // The notices list every repo's: one repo's pass leaves them be.
        if only.is_none() {
            self.notices(&mut pass);
        }
        Ok(!pass.failed)
    }

    /// One repo's stuck PRs, all to one job: they usually share a cause (a
    /// toolchain bump, a lint the new versions trip), and one job per PR
    /// would fix it several times over, side by side.
    fn repo(&self, project: &str, repo: &str, who: &Who, steward: &Steward, pass: &mut Pass) {
        // Who its majors' verdicts are sealed for, who lands it, and where
        // its proofs come from: conaryd and its flow configuration when the
        // landing record gives it the repo (or is handing it over to it),
        // else the steward's repos.json. A record or flow configuration it
        // can't read fails the pass and hands nothing over.
        let conaryd = match self.conaryd(repo) {
            Ok(conaryd) => conaryd,
            Err(Broke(why)) => {
                complain(&format!("{}: {why}", self.name));
                pass.failed = true;
                return;
            }
        };
        // Whether its own setting lets its work move (admit.rs): settings
        // that can't be read fail the pass and hand nothing over.
        let allowed = match self.allowed(repo) {
            Ok(allowed) => allowed,
            Err(Broke(why)) => {
                complain(&format!("{}: {why}", self.name));
                pass.failed = true;
                return;
            }
        };
        let info = if conaryd {
            match steward::from_flow(self.flow.as_deref(), repo) {
                Ok(info) => info,
                Err(why) => {
                    complain(&format!("{}: {why}", self.name));
                    pass.failed = true;
                    return;
                }
            }
        } else {
            steward.repo(repo, now())
        };
        let prs = match self.list(repo) {
            Ok(prs) => prs,
            Err(Broke(why)) => {
                complain(&why);
                pass.failed = true;
                return;
            }
        };
        let mut sweep = Sweep {
            cfg: self,
            repo,
            who,
            info: &info,
            conaryd,
            allowed,
            waiting: 0,
            labelled: false,
            next: None,
        };
        let mut handed = Vec::new();
        for pr in &prs {
            match sweep.pr(Pr(pr), pass) {
                Ok(Some(h)) => handed.push(h),
                Ok(None) => {}
                Err(Broke(why)) => {
                    complain(&format!("{}: {why}", self.name));
                    pass.failed = true;
                    return;
                }
            }
        }
        if sweep.waiting > 0 {
            say(&format!(
                "{repo}: its settings don't let its work move, so {} of its PRs wait till they do (its security fixes don't)",
                sweep.waiting
            ));
        }
        if let Err(Broke(why)) = self.book(repo, sweep.next) {
            complain(&why);
            pass.failed = true;
            return;
        }
        // Each one's key, and the handover's that names its job, is kept
        // before its job starts, so a key that can't be kept hands nothing
        // over pass after pass; a job that reads as not started gives the
        // PRs back to the next pass, and keeps the handover, which names
        // one that started all the same.
        let start = |handed: &[Handed]| self.start(project, repo, &info, handed);
        let kept = match job::keep(&self.name, repo, handed, start) {
            Ok(kept) => kept,
            Err(Broke(why)) => {
                complain(&format!("{}: {why}", self.name));
                pass.failed = true;
                return;
            }
        };
        if kept.broke {
            pass.failed = true;
        }
        if kept.handed.is_empty() {
            return;
        }
        if let Err(Broke(why)) = self.hand(repo, &kept.handed, &kept.start, &kept.handover) {
            complain(&format!("{}: {why}", self.name));
            pass.failed = true;
            for (files, before) in kept.was {
                job::give_back(&self.name, &files, before);
            }
        }
    }

    /// The majors waiting on the owner, in one notice: the held ones apart
    /// from the ok ones in repos nothing lands. One that doesn't merge
    /// where the steward or conaryd lands it is stuck there, not the
    /// owner's (the steward's stalls are the stall watchdog's). And the security
    /// fixes stuck a day.
    fn notices(&self, pass: &mut Pass) {
        let held = pass.held.trim_end_matches('\n');
        let ready = pass.ready.trim_end_matches('\n');
        let mut parts = Vec::new();
        if !held.is_empty() {
            parts.push(format!(
                "A Claude job read these and held them; its comment on each PR says why. They need a decision before they merge:\n{held}"
            ));
        }
        if !ready.is_empty() {
            parts.push(format!(
                "A Claude job read these and cleared them, and their CI is green, but nothing lands their repos' PRs (neither the autoland steward nor conaryd has them), so nothing merges them:\n{ready}"
            ));
        }
        let majors = if parts.is_empty() {
            self.notify(&["close", "majors", "No major updates waiting."])
        } else {
            self.notify(&[
                "open",
                "majors",
                "Major updates waiting on you",
                &parts.join("\n\n"),
            ])
        };
        let stuck = pass.stuck.trim_end_matches('\n');
        let security = if stuck.is_empty() {
            self.notify(&["close", "security", "No security updates stuck."])
        } else {
            self.notify(&[
                "open",
                "security",
                "Security updates stuck",
                &format!(
                    "Renovate opened these security fixes over a day ago and they haven't merged. A red one goes to a Claude job every day; if the same one keeps failing, the cause is probably outside the repo (its CI runner, a broken default branch):\n{stuck}"
                ),
            ])
        };
        pass.failed |= !(majors && security);
    }

    /// HOST-notify `words`: whether it worked.
    fn notify(&self, words: &[&str]) -> bool {
        let notify = &self.tools.notify;
        let why = match Command::new(notify)
            .args(words)
            .stdin(Stdio::null())
            .status()
        {
            Ok(s) if s.success() => return true,
            Ok(s) => format!("{} {}: {s}", notify.display(), words[0]),
            Err(e) => format!("{}: {e}", notify.display()),
        };
        complain(&format!("{}: {why}", self.name));
        false
    }

    /// The GitHub repo the clone at `dir` is of, as its remote spells it.
    fn origin(&self, dir: &Path) -> Option<String> {
        let mut git = Command::new(&self.tools.git);
        git.arg("-C").arg(dir).args(["remote", "get-url", "origin"]);
        let out = git
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let url = trimmed(out.stdout);
        let repo = url
            .strip_prefix("https://github.com/")
            .or_else(|| url.strip_prefix("git@github.com:"))
            .unwrap_or(&url);
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        repo.contains('/').then(|| repo.to_string())
    }

    /// What `program args` printed, whatever it exited with; what it says
    /// on stderr goes nowhere.
    fn said(&self, program: &Path, args: &[&str]) -> Vec<u8> {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|o| o.stdout)
            .unwrap_or_default()
    }

    /// `program args`, all it says going nowhere, and whatever comes of it.
    fn quietly(&self, program: &Path, args: &[&str]) {
        let _ = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Who the sweep reads and asks as.
struct Who {
    /// Whose sealed verdicts count: the jobs' login.
    me: String,
    /// Who Renovate comments as, as REST spells it.
    renovate: String,
}

/// What a whole pass tells the owner, and whether all of it worked.
#[derive(Default)]
struct Pass {
    held: String,
    ready: String,
    stuck: String,
    failed: bool,
}

/// A PR handed to the repo's job: its line in the task, the head and base
/// it's handed over on if it's a major (the verdicts the job is handed are
/// sealed on those), and what it's kept as handed over for once the job has
/// it.
struct Handed {
    line: String,
    major: Option<Major>,
    key: PathBuf,
    want: String,
}

/// Something it needed broke.
struct Broke(String);

/// One repo's sweep.
struct Sweep<'a> {
    cfg: &'a Config,
    repo: &'a str,
    who: &'a Who,
    info: &'a steward::Repo,
    /// Whether its majors' verdicts are sealed for conaryd (v2).
    conaryd: bool,
    /// Whether its own setting lets its work move (admit.rs): where it
    /// doesn't, only its security fixes are handed over.
    allowed: bool,
    /// Its PRs left alone for that that would otherwise have been taken
    /// up: red, or a major.
    waiting: usize,
    /// Whether the labels a job puts on a major are there yet.
    labelled: bool,
    /// Earliest refresh deadline in this repo.
    next: Option<i64>,
}

impl Sweep<'_> {
    fn wake(&mut self, at: i64) {
        self.next = Some(self.next.map_or(at, |was| was.min(at)));
    }

    /// One of its Renovate PRs: what it's handed over for, if it is.
    #[expect(clippy::too_many_lines, reason = "legacy; split by job")]
    fn pr(&mut self, pr: Pr, pass: &mut Pass) -> Result<Option<Handed>, Broke> {
        let (cfg, repo, who) = (self.cfg, self.repo, self.who);
        let n = pr.text("number");
        let sha = pr.text("headRefOid");
        let base = pr.text("baseRefName");
        let title = pr.text("title");
        let branch = pr.text("headRefName");
        // A proof the steward has run on a machine (proofs) is no CI to
        // wait for: a major's job runs it itself.
        let checks = pr.checks(&cfg.settled, &self.info.proof_names);
        let count = |f: &dyn Fn(&pr::Check) -> bool| checks.iter().filter(|c| f(c)).count();
        let red = count(&|c| c.state == State::Red);
        let pending = count(&|c| c.state == State::Pending);
        let running = count(&|c| c.state == State::Pending && !c.proof);
        let finished = pr::finished(&checks);
        // No checks at all isn't "passed CI": nothing has tested it yet.
        let untested = checks.is_empty();
        let major = pr.major();
        let security = pr.security();
        let key = cfg.state.join(format!("{}-{n}", repo.replace('/', "_")));
        let seen = fs::read(&key).map(trimmed).unwrap_or_default();
        // A major's key also says the job was handed sealed verdicts on
        // this base, so one retargeted since (or handed over before its
        // task carried them) is handed over once more.
        // Where conaryd lands, the verdicts seal the PR's revision as its
        // flow reads it, the description included (Renovate rewrites it):
        // a key that names it, and its form, hands it over again once that
        // changes, or the repo changes hands.
        let revision = (major && self.conaryd).then(|| {
            let raw = |k| pr.0.get(k).and_then(Value::as_str).unwrap_or("");
            Revision::for_parts(sha.clone(), base.clone(), raw("title"), raw("body"))
        });
        let mut want = sha.clone();
        if let Some(r) = &revision {
            want = format!("{sha} v2 verdicts sealed for {base} on {}", r.description);
        } else if major {
            want = format!("{sha} verdicts sealed for {base}");
        }
        if security {
            want = format!("{sha} {}", jiff::ZonedDateTime::now().strftime("%Y-%m-%d"));
        }
        // Red since it was handed over (a proof run later, say): another
        // job fixes that, verdict or not. Otherwise a major's key names the
        // CI its job was handed: CI that finishes again on the same head,
        // after a job reran it and left (as LoK-web#598's did) or turned up
        // after the job saw none, brings another job if there's still no
        // verdict, once the one before has left (job.rs).
        if red > 0 {
            want.push_str(" red");
        } else if major {
            want.push_str(&format!(" after CI {finished}"));
        }
        // The newest one with its seal, of our own login's for this head on
        // this base; where conaryd lands, the one its flow would read, of
        // the form sealed for it alone.
        let mut verdict = String::new();
        let mut posted = 0;
        if major && !who.me.is_empty() {
            let said = cfg.said(
                &cfg.tools.gh,
                &["pr", "view", &n, "-R", repo, "--json", "comments"],
            );
            if let Some(r) = &revision {
                let read = self.issued(&n, r, &pr::issuances(&said, &who.me));
                verdict = read.verdict.unwrap_or_default();
                posted = read.highest;
            } else {
                for (v, mac) in pr::verdicts(&said, &who.me, &sha, &base) {
                    if self.sealed(&n, &v, &sha, &base, &mac) {
                        verdict = v;
                    }
                }
            }
        }
        let url = format!("https://github.com/{repo}/pull/{n}");
        let on_hold = cfg.held.iter().any(|l| pr.labelled(l));
        if major && verdict == "held" {
            pass.held.push_str(&format!("- {title}: {url}\n"));
        } else if major
            && verdict == "ok"
            && !on_hold
            && self.info.landing == steward::Landing::Nobody
            && red == 0
            && pending == 0
        {
            // One with no CI at all is listed too, saying so: nothing else
            // would bring it to anyone.
            let note = if untested {
                " (no checks ran on it)"
            } else {
                ""
            };
            pass.ready.push_str(&format!("- {title}: {url}{note}\n"));
        }
        if security && pr.created().is_some_and(|at| now() - at > SECURITY_DAY) {
            let why = if red > 0 {
                "its CI fails"
            } else if untested {
                "nothing has tested it"
            } else if pending > 0 {
                "its CI hasn't finished"
            } else {
                "its CI is green and it still hasn't merged"
            };
            // A red one goes to a job, which waits on the repo's setting.
            let paused = if self.allowed || red == 0 {
                ""
            } else {
                "; its repo's settings don't let its work move, so the job it's handed waits till they do"
            };
            pass.stuck
                .push_str(&format!("- {title}: {url} ({why}{paused})\n"));
        }
        // Held, as the steward has it: someone keeps it as it is (waiting
        // on another PR, a deploy, the owner), so no job pushes to it and
        // no refresh is asked for. Taking the label off is a PR event, which
        // starts a pass that takes it up again.
        if on_hold {
            return Ok(None);
        }
        // A rebase! title has Renovate redo the branch on each of its runs,
        // each of whose pushes starts the next, until someone takes it off:
        // the sweep does, and leaves the PR for a pass after, which waits out
        // a run that read it (handing over, below).
        if let Some(rest) = title.strip_prefix(TITLE) {
            self.wake(now() + cfg.lock_wait.pass as i64);
            self.retitle(&n, rest.trim_start());
            return Ok(None);
        }
        // In a repo whose own setting doesn't let its work move, all but a
        // security fix wait: nothing is asked of Renovate, no label is made
        // or taken off, and no job starts, so no key is kept and the PR is
        // taken up afresh once it's allowed. Taking off a rebase! title,
        // above, is all it does there: that only stops Renovate redoing the
        // branch run after run. A security fix is handed over as anywhere
        // else: proj parks its job till the repo is allowed, and a parked
        // job is at work (below), so it isn't handed over again meanwhile.
        if !self.allowed && !security {
            if red > 0 || major {
                self.waiting += 1;
            }
            return Ok(None);
        }
        // The job it was handed to, still at work on it, gets no second
        // beside it, whatever has changed since (its own push, CI finishing
        // again): nor does anything here touch it under that job. Its
        // turn's end brings this repo's pass again.
        if let Some(id) = cfg.at_work(&key)? {
            say(&format!("{repo}#{n}: its job {id} is still at work"));
            return Ok(None);
        }
        // A head whose refresh request was taken back for a job (below) has
        // done with requests: when, and how many times it was asked.
        let released = with_suffix(&key, ".released");
        let (rel_sha, mut rel_tries, mut rel_at) = taken_back(&released);
        if rel_sha != sha {
            (rel_tries, rel_at) = (0, 0);
        }
        // A lock file refresh whose one red check is Renovate's artifacts,
        // from lock-age refusing it only because nothing in it is old
        // enough yet, is no fix for a job: it waits for the time Renovate's
        // comment on it gives (lock_wait.rs). Then Renovate is asked to
        // refresh it again, as it won't by itself while the branch doesn't
        // conflict: the rebase label, which its next run reads, whatever its
        // config, and takes off. Each ask counts, whether GitHub took it,
        // refused it or never answered: the labels on the next pass say
        // which. A request
        // still standing six hours on, or three that went without the head
        // or the time moving, and it's red CI for a job, once a Renovate
        // run that read the last one is over: Renovate having taken it
        // counts as taking it back.
        let reds: Vec<&Value> = checks
            .iter()
            .filter(|c| c.state == State::Red)
            .map(|c| &c.name)
            .collect();
        let standing = pr.labelled(REQUEST);
        // Keep retrying requests and their release without another delivery.
        let artifacts = reds == [&Value::from(ARTIFACTS)];
        if standing || artifacts {
            self.wake(now() + cfg.lock_wait.pass as i64);
        }
        if artifacts && !who.renovate.is_empty() && seen != format!("{sha} red") && rel_sha != sha {
            let ripe = cfg
                .pages(&format!("repos/{repo}/issues/{n}/comments"))
                .and_then(|pages| lock_wait::ripe(&pages, &who.renovate));
            if let Some(ripe) = ripe {
                let now = now();
                if ripe > now {
                    self.wake(ripe);
                }
                let was: Vec<&str> = seen
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .split_whitespace()
                    .collect();
                let word = |i: usize| was.get(i).copied().unwrap_or_default();
                let (mut tries, mut at) = (number(word(3)), number(word(4)));
                if format!("{} {} {}", word(0), word(1), word(2))
                    != format!("{sha} refreshed {ripe}")
                {
                    (tries, at) = (0, 0);
                }
                let wait = if standing {
                    cfg.lock_wait.standing
                } else {
                    cfg.lock_wait.pass
                } as i64;
                if now < ripe || now - at < wait {
                    return Ok(None);
                } else if !standing && tries < cfg.lock_wait.asks as i64 {
                    write(
                        &key,
                        &format!("{sha} refreshed {ripe} {} {now}\n", tries + 1),
                    )?;
                    self.request(&n, true);
                    return Ok(None);
                } else if !standing {
                    write(&released, &format!("{sha} 0 {now}\n"))?;
                    return Ok(None);
                }
            }
        }
        if red == 0 && !major {
            return Ok(None);
        }
        // A major waits for its CI to finish, unless some of it is red
        // already: its verdict is read off finished CI, and a job handed
        // one still running has to wait it out. Its CI finishing starts
        // this again. Its proofs it doesn't wait for: its job runs those.
        if red == 0 && running > 0 {
            return Ok(None);
        }
        if seen == want {
            return Ok(None);
        }
        // A job that pushed its fix and then cleared the new head is done:
        // nothing for another job to do there.
        if !verdict.is_empty() && red == 0 {
            write(&key, &format!("{want}\n"))?;
            return Ok(None);
        }
        // A refresh request still standing (the rebase label, ours or anyone's)
        // has Renovate redo the branch over whatever a job pushes, as it
        // does for no other branch someone else pushed to: it comes off
        // first. A Renovate run that read it before may still be going, so
        // the job waits out the longest one. Three times, ten minutes
        // apart, that GitHub kept the label, whether it refused or never
        // answered, and the job is handed it to take off itself.
        let mut request = String::new();
        let now = now();
        let release_gap = cfg.lock_wait.release_gap as i64;
        if standing && (rel_tries < cfg.lock_wait.releases as i64 || now - rel_at < release_gap) {
            if now - rel_at >= release_gap {
                write(&released, &format!("{sha} {} {now}\n", rel_tries + 1))?;
                self.request(&n, false);
            }
            return Ok(None);
        } else if standing {
            request = format!(
                "; it has the {REQUEST} label, which has Renovate redo the branch over what you push: take the label off first, and push nothing to it for {} minutes after, while a Renovate run that read it may still be going",
                cfg.renovate_run / 60
            );
        } else if rel_sha == sha && now - rel_at < cfg.renovate_run as i64 {
            self.wake(now + cfg.lock_wait.pass as i64);
            return Ok(None);
        }
        // Nor while a run that read a request that came off since (Renovate
        // took it, or someone else did, on this head or an old one) may be
        // going still, or while the PR's timeline can't say.
        if !standing
            && self
                .request_gone(&n)
                .is_none_or(|at| at.is_some_and(|at| now - at < cfg.renovate_run as i64))
        {
            self.wake(now + cfg.lock_wait.pass as i64);
            return Ok(None);
        }
        if major {
            // The job labels what it read; the labels have to exist first.
            if !self.labelled {
                for (label, color, what) in [
                    (
                        OK,
                        "0e8a16",
                        "Major update a Claude job read: fine to merge as it is",
                    ),
                    (
                        HELD,
                        "d93f0b",
                        "Major update a Claude job read: needs a decision first (see its comment)",
                    ),
                ] {
                    cfg.quietly(
                        &cfg.tools.gh,
                        &[
                            "label",
                            "create",
                            label,
                            "-R",
                            repo,
                            "--force",
                            "--color",
                            color,
                            "--description",
                            what,
                        ],
                    );
                }
                self.labelled = true;
            }
            // The old head's labels would mislead a reader; the marker is
            // what counts.
            if pr.labelled(OK) || pr.labelled(HELD) {
                cfg.quietly(
                    &cfg.tools.gh,
                    &[
                        "pr",
                        "edit",
                        &n,
                        "-R",
                        repo,
                        "--remove-label",
                        OK,
                        "--remove-label",
                        HELD,
                    ],
                );
            }
        }
        let why = match (major, red > 0) {
            (true, true) => "a major version bump, and its CI fails",
            (true, false) => "a major version bump",
            (false, _) => "its CI fails",
        };
        Ok(Some(Handed {
            line: format!("- #{n} \"{title}\" (branch {branch}): {why}{request}\n"),
            major: major.then(|| Major {
                n,
                sha,
                base,
                v2: revision.map(|revision| V2 { revision, posted }),
            }),
            key,
            want,
        }))
    }
}

/// The projects in `dir`, as a shell's `DIR/*/ DIR/.*/` has them: its
/// folders, and links to folders, the hidden ones last.
fn projects(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    let (hidden, shown): (Vec<String>, Vec<String>) =
        names.into_iter().partition(|n| n.starts_with('.'));
    shown.into_iter().chain(hidden).collect()
}

/// When a request on PR `key`'s head was last taken back, and how many
/// times: (the head, tries, when), none of it when there's none.
fn taken_back(path: &Path) -> (String, i64, i64) {
    if !path.is_file() {
        return (String::new(), 0, 0);
    }
    let text = fs::read(path).map(trimmed).unwrap_or_default();
    let words: Vec<&str> = text
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    let word = |i: usize| words.get(i).copied().unwrap_or_default();
    (word(0).to_string(), number(word(1)), number(word(2)))
}

/// A number the sweep wrote, 0 when it isn't one.
fn number(word: &str) -> i64 {
    word.parse().unwrap_or(0)
}

/// `path` with `suffix` on its name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

fn write(path: &Path, text: &str) -> Result<(), Broke> {
    fs::write(path, text).map_err(|e| Broke(format!("{}: {e}", path.display())))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// A JSON value as jq's string interpolation (and `jq -r`) shows it: a
/// string as itself, anything else (none at all as null) as JSON.
pub(crate) fn shown(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => "null".into(),
    }
}

#[cfg(test)]
mod tests;
