//! The proof producer (Conary's `docs/m6-plugins.md`, P): a long-lived
//! service with its own user and its own key, which the flow's proof plugin
//! forwards each `proof` and `prepare` request to, from the flow's
//! controller alone (burrow-producer's socket).
//!
//! - Each check's recipe is the flow's settings' (`settings.proofs`), read
//!   for each request, never the request's or the PR's. A `Job` recipe is a
//!   model's work, never a proof: the request is refused.
//! - The commit's tree is checked against GitHub's, and the commit fetched
//!   into the producer's mirror, which the worker reads.
//! - The work runs as another user, the worker's, in a unit of its own
//!   (`UNIT@ID.service`, [`crate::work`]), which can't read the key: a
//!   proof runs the repo's own code. The verdict is the worker's exit, as
//!   systemd keeps it (never a file the repo's code could write), and the
//!   log is what it printed. A worker that broke says why in its log's
//!   last line of its own, which the reason carries.
//! - A proof is its own record and check run, started before the work:
//!   once the work has a verdict it's kept, signed for the commit it ran
//!   on alone, and published. Work abandoned or ended with no verdict
//!   withdraws it (its run `cancelled`), and signs nothing.
//! - A `prepare` readies a `Build` recipe's inputs but its VM tests (in
//!   the worker's unit too, in a heavy slot, one a repo at a time, in the
//!   order they're asked) and posts nothing. It always answers ready: one
//!   that failed leaves the verdict to the proof, which runs the VM tests.
//!
//! Every request runs new work: nothing here is cached, so another commit
//! with the same tree runs again, and is signed for itself.
use crate::plugin::{Bench, Config, ENGINE};
use crate::strikes::Strikes;
use crate::turns::{Turn, Turns};
use crate::work::{FAILED, Mode, PASSED, SPEC, Spec};
use burrow_github::{Api, call};
use burrow_producer::publish;
use burrow_producer::records::{Record, Records, Target};
use burrow_producer::serve::Work;
use burrow_producer::sign::{Proof, Signer};
use burrow_producer::units::{Ended, Units, run_id};
use conary_core::plugin::{
    Answer, CheckResult, Executed, Identity, Request, Response, Task, Verdict, version,
};
use conary_github::flow::{self, Recipe};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// A GitHub to ask, new for each request.
pub type GitHub = Box<dyn Fn() -> Box<dyn Api> + Send + Sync>;

pub struct Producer {
    pub cfg: Config,
    pub github: GitHub,
    pub units: Box<dyn Units>,
    signer: Signer,
    records: Records,
    /// Per-repository lock serializing bare-mirror access (`fetch` and `lay`).
    mirrors: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Each repository's turn to run a `Build` preparation unit: one at a
    /// time, so concurrent prepares never flood heavy slots or units, in the
    /// order they're asked for.
    prepares: Turns,
    /// Each head's builds that gave no verdict ([`crate::strikes`]).
    strikes: Strikes,
}

impl Producer {
    pub fn new(
        cfg: Config,
        github: GitHub,
        units: Box<dyn Units>,
        signer: Signer,
    ) -> Result<Self, String> {
        let records = Records::open(&cfg.state.join("records"))
            .map_err(|e| format!("{}: {e}", cfg.state.join("records").display()))?;
        for dir in ["git", "runs"] {
            let dir = cfg.state.join(dir);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o750)
                .create(&dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let strikes = Strikes::open(&cfg.state.join("broke"))?;
        Ok(Self {
            strikes,
            cfg,
            github,
            units,
            signer,
            records,
            mirrors: Mutex::new(HashMap::new()),
            prepares: Turns::default(),
        })
    }

    fn mirror_lock(&self, repo: &str) -> Arc<Mutex<()>> {
        let mut mirrors = self.mirrors.lock().unwrap_or_else(|e| e.into_inner());
        mirrors
            .entry(repo.to_lowercase())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// The repo's turn to prepare a build: one at a time, in the order
    /// they're asked for, or none once the request is abandoned.
    fn prepare_slot(&self, repo: &str, work: &Work) -> Result<Turn<'_>, String> {
        self.prepares
            .take(&repo.to_lowercase(), || work.abandoned())
            .ok_or_else(|| "the request was abandoned".into())
    }

    /// At startup: stop every run a restart left, finish what a crash left of
    /// each record (committed published, any other withdrawn), then reconcile
    /// leftover run folders so published verdicts clear strikes while
    /// interrupted or withdrawn runs count toward the retry limit.
    pub fn reconcile(&self) -> Result<usize, String> {
        for id in self.units.loaded()? {
            self.units.stop(&id)?;
        }
        let runs = self.cfg.state.join("runs");
        publish::reconcile_and::<Proof>(
            &mut *(self.github)(),
            &self.records,
            &self.signer,
            &mut |is_published| {
                let mut paths = Vec::new();
                for entry in fs::read_dir(&runs).map_err(|e| format!("{}: {e}", runs.display()))? {
                    paths.push(entry.map_err(|e| e.to_string())?.path());
                }
                paths.sort_by_cached_key(|path| (run_event_time(path), path.clone()));
                for path in paths {
                    if run_record_published(&path, is_published)? {
                        let spec = read_spec_required(&path)?;
                        let key = Strikes::key(&spec.repo, &spec.head, &spec.check, &spec.recipe);
                        self.strikes.clear(&key)?;
                    } else if let Some(spec) = read_spec_optional(&path)? {
                        let run_id = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let key = Strikes::key(&spec.repo, &spec.head, &spec.check, &spec.recipe);
                        let last = said(&path.join(crate::LOG), &self.cfg.state)
                            .unwrap_or_else(|| "interrupted by producer restart".into());
                        self.strikes.record_run(&key, &run_id, Some(&last))?;
                    }
                    fs::remove_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                }
                if let Ok(dir) = fs::File::open(&runs) {
                    let _ = dir.sync_all();
                }
                Ok(())
            },
        )
    }

    /// One request: its answer, or why there's none.
    pub fn handle(&self, request: Request, work: &Work) -> Result<Response, String> {
        if version(&request.contract).is_none_or(|v| v < 4) {
            return Err(format!(
                "{} names no commit: a proof needs conary-plugin v4",
                request.contract
            ));
        }
        let (mode, repo, head, tree, checks) = match &request.task {
            Task::Proof {
                repo,
                head,
                tree,
                checks,
            } => (Mode::Proof, repo, head, tree, checks),
            Task::Prepare {
                repo,
                head,
                tree,
                checks,
            } => (Mode::Prepare, repo, head, tree, checks),
            _ => return Err("the proof producer proves and prepares alone".into()),
        };
        if !named(repo) {
            return Err(format!("{repo:?} isn't OWNER/REPO"));
        }
        if !id(head) || !id(tree) {
            return Err("a proof names its commit and tree by their full ids".into());
        }
        if checks.is_empty() {
            return Err("a proof names its checks".into());
        }
        let recipes = self.recipes(repo, checks)?;
        let mut api = (self.github)();
        let theirs = call(
            &mut *api,
            "GET",
            &format!("repos/{repo}/git/commits/{head}"),
            None,
            None,
        )?
        .json()?;
        if theirs["tree"]["sha"].as_str() != Some(tree.as_str()) {
            return Err(format!("{tree} isn't {head}'s tree on GitHub"));
        }
        self.fetch(repo, head, tree)?;
        let answer = match mode {
            Mode::Prepare => self.prepare(repo, head, tree, &recipes, work)?,
            Mode::Proof => {
                let mut results = Vec::new();
                for (asked, (name, recipe)) in checks.iter().zip(&recipes) {
                    results
                        .push(self.prove(&mut *api, repo, head, tree, asked, name, recipe, work)?);
                }
                Answer::Proof {
                    results,
                    head: Some(head.clone()),
                }
            }
        };
        Ok(Response {
            contract: request.contract,
            by: Identity {
                engine: ENGINE.into(),
                session: None,
            },
            execution: request.execution.map(|e| Executed {
                model: None,
                effort: None,
                context: e.context,
            }),
            answer,
        })
    }

    /// Each check's recipe, as the repo's flow settings name it, read now.
    fn recipes(&self, repo: &str, checks: &[String]) -> Result<Vec<(String, Recipe)>, String> {
        let path = self.cfg.flow(repo);
        let text = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let flow: flow::Config =
            serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        checks
            .iter()
            .map(|check| match flow.settings.proof_recipe(check) {
                None => Err(format!("{check} has no recipe in the flow's settings")),
                Some((_, Recipe::Job(_))) => Err(format!(
                    "{check}'s recipe is a job, a model's work: a proof is a program"
                )),
                Some((name, recipe)) => Ok((name.clone(), recipe.clone())),
            })
            .collect()
    }

    /// The commit fetched into the repo's mirror, as `refs/proof/HEAD`,
    /// with `tree` its tree there too: as the App, whose environment the
    /// producer runs in names git's only credential helper (github.nix).
    fn fetch(&self, repo: &str, head: &str, tree: &str) -> Result<(), String> {
        let lock = self.mirror_lock(repo);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mirror = self.cfg.mirror(repo);
        if let Some(parent) = mirror.parent() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o750)
                .create(parent)
                .map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let git = |args: &[&str]| -> Result<String, String> {
            let out = Command::new(&self.cfg.git)
                .args(args)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("git: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "git {}: {}",
                    args.first().copied().unwrap_or_default(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        let at = mirror.to_string_lossy().into_owned();
        if !mirror.is_dir() {
            git(&["init", "-q", "--bare", &at])?;
        }
        let url = format!("{}/{repo}.git", self.cfg.github.trim_end_matches('/'));
        git(&[
            "-C",
            &at,
            "fetch",
            "-q",
            "--no-tags",
            &url,
            &format!("+{head}:refs/proof/{head}"),
        ])?;
        let got = git(&[
            "-C",
            &at,
            "rev-parse",
            "--verify",
            "-q",
            &format!("{head}^{{tree}}"),
        ])?;
        if got != tree {
            return Err(format!("{head}'s tree is {got}, not {tree}"));
        }
        Ok(())
    }

    /// Run `id`'s unit, to its end, and let go of it: how it ended, the
    /// digest of what it printed and its own last word ([`said`]), read
    /// once nothing of it is left running. Its mirror copy is cleaned up here,
    /// while `runs/<id>` (`spec.json` and `log`) stays until the caller
    /// records any strike or finishes the run.
    fn run(&self, id: &str, spec: &Spec, work: &Work) -> Result<Ran, String> {
        let laid = {
            let lock = self.mirror_lock(&spec.repo);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            lay(self.cfg.bench(), &self.cfg.mirror(&spec.repo), id, spec)
        };
        let ran = laid.and_then(|()| {
            let until = Instant::now() + Duration::from_secs(self.cfg.timeout + 60);
            self.units.run(id, work, until)
        });
        let stopped = self.units.stop(id);
        let log = digest(&self.cfg.log(id));
        let said = said(&self.cfg.log(id), &self.cfg.state);
        let _ = fs::remove_dir_all(self.cfg.repo(id));
        let ended = ran?;
        stopped.map_err(|e| format!("its unit wouldn't stop: {e}"))?;
        Ok(Ran {
            ended,
            log: log?,
            said,
        })
    }

    fn remove_run(&self, id: &str) {
        let _ = fs::remove_dir_all(self.cfg.run(id));
        if let Ok(runs) = fs::File::open(self.cfg.state.join("runs")) {
            let _ = runs.sync_all();
        }
    }

    fn remove_run_durable(&self, id: &str) -> Result<(), String> {
        let run = self.cfg.run(id);
        match fs::remove_dir_all(&run) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", run.display())),
        }
        let runs = self.cfg.state.join("runs");
        fs::File::open(&runs)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("{}: {e}", runs.display()))
    }

    fn record_strike(&self, key: &str, id: &str, why: Option<&str>) -> bool {
        let run_dir = self.cfg.run(id);
        self.strikes
            .record_run_or(key, id, why, |stamp| write_event_stamp(&run_dir, stamp))
            .is_ok()
    }

    fn strike_and_remove(&self, key: &str, id: &str, why: Option<&str>) {
        if self.record_strike(key, id, why) {
            self.remove_run(id);
        }
    }

    fn keep_run_record(&self, run_dir: &Path, rec_id: &str) -> Result<(), String> {
        burrow_process::durable::write_private(run_dir.join(RECORD), rec_id.as_bytes())
            .map_err(|e| e.to_string())
    }

    fn commit_with_stamp(
        &self,
        run_dir: &Path,
        commit: &mut publish::Commit<'_>,
    ) -> Result<(), String> {
        self.strikes
            .with_lock_and_stamp(|stamp| try_write_event_stamp(run_dir, stamp), commit)
    }

    fn publish_proof(
        &self,
        api: &mut dyn Api,
        work: &Work,
        record: &mut Record<Proof>,
        proof: Proof,
        key: &str,
        id: &str,
    ) -> Result<(), String> {
        let run_dir = self.cfg.run(id);
        // A verdict that isn't delivered is none to the flow, which asks
        // again: counted, as a run with no verdict is.
        if let Err(why) = self
            .records
            .keep(record, proof)
            .and_then(|()| self.keep_run_record(&run_dir, record.id()))
        {
            self.strike_and_remove(key, id, Some(&why));
            publish::withdraw(api, &self.records, record)?;
            return Err(why);
        }
        if let Err(why) = publish::complete_around_commit(
            api,
            &self.records,
            &self.signer,
            work,
            record,
            |commit| self.commit_with_stamp(&run_dir, commit),
        ) {
            if record.committed() {
                // Preserve the commit-time event stamp on `runs/<id>/event` so a
                // deferred in-process strike cannot move this committed verdict past
                // a later concurrent failure before startup reconciles it.
                let _ = self.strikes.record_run(key, id, Some(&why));
            } else {
                if record.end().is_none() {
                    let _ = publish::withdraw(api, &self.records, record);
                }
                if self.record_strike(key, id, Some(&why)) {
                    self.remove_run(id);
                }
            }
            return Err(why);
        }
        let _ = self.strikes.clear_and_or(
            key,
            id,
            || self.remove_run_durable(id),
            |stamp| write_event_stamp(&run_dir, stamp),
        );
        Ok(())
    }

    /// One check proved on `head`: its record and check run first, then
    /// the run, then its verdict signed for that commit and published.
    #[allow(clippy::too_many_arguments)]
    fn prove(
        &self,
        api: &mut dyn Api,
        repo: &str,
        head: &str,
        tree: &str,
        asked: &str,
        name: &str,
        recipe: &Recipe,
        work: &Work,
    ) -> Result<CheckResult, String> {
        // A check that has had its runs with no verdict on this head isn't
        // run again: nothing is started, and the flow hears why. One let
        // in holds its place in the count until it's over. Every run that
        // starts ends counted, or with a verdict delivered, which clears
        // the count.
        let key = Strikes::key(repo, head, name, recipe);
        let _admitted = self
            .strikes
            .admit(&key, head)
            .map_err(|why| format!("{name}: {why}"))?;
        let mut record = self
            .records
            .begin::<Proof>(Target {
                repo: repo.into(),
                head: head.into(),
                check: name.into(),
            })
            .map_err(|e| e.to_string())?;
        publish::start(api, &self.records, &mut record)?;
        let spec = Spec {
            mode: Mode::Proof,
            repo: repo.into(),
            head: head.into(),
            tree: tree.into(),
            check: name.into(),
            recipe: recipe.clone(),
        };
        let id = run_id();
        let passed = match self.run(&id, &spec, work) {
            Ok(Ran {
                ended: Ended::Exited(PASSED),
                log,
                said,
            }) => Ok((true, log, said)),
            Ok(Ran {
                ended: Ended::Exited(FAILED),
                log,
                said,
            }) => Ok((false, log, said)),
            Ok(ran) => {
                self.strike_and_remove(&key, &id, ran.said.as_deref());
                Err(ran.broke(name))
            }
            // Its run never got as far as an end (its folder, its unit, a
            // wait that ran out): no verdict, counted, unless the request
            // went.
            Err(why) => {
                if work.abandoned() {
                    self.remove_run(&id);
                } else {
                    self.strike_and_remove(&key, &id, Some(&why));
                }
                Err(format!("{name}: {why}"))
            }
        };
        let (passed, log, said) = match passed {
            Ok(got) => got,
            Err(why) => {
                publish::withdraw(api, &self.records, &mut record)?;
                return Err(why);
            }
        };
        let proof = Proof {
            repo: repo.into(),
            head: head.into(),
            tree: tree.into(),
            check: name.into(),
            recipe: recipe.clone(),
            passed,
            log,
        };
        self.publish_proof(api, work, &mut record, proof, &key, &id)?;
        Ok(CheckResult {
            check: asked.into(),
            verdict: if passed { Verdict::Pass } else { Verdict::Fail },
            // A fail says why in its worker's own last word: what failed
            // to build or evaluate, or the command's exit.
            why: match (passed, said) {
                (true, _) => format!("{name} ran here on {head} and passed"),
                (false, Some(said)) => format!("{name} ran here on {head} and failed: {said}"),
                (false, None) => format!("{name} ran here on {head} and failed"),
            },
        })
    }

    /// Whether the checks' inputs are ready, and whether proving them needs
    /// a slot: a `Build` recipe's readied in the worker's unit (everything
    /// it's built from but VM tests, [`crate::inputs`]), a `Run` recipe's
    /// ready once the commit is fetched, and always needing one. Always
    /// ready: a prepare that failed needs the slot, and the proof says
    /// whether the PR or the machine failed.
    fn prepare(
        &self,
        repo: &str,
        head: &str,
        tree: &str,
        recipes: &[(String, Recipe)],
        work: &Work,
    ) -> Result<Answer, String> {
        let _slot = if recipes.iter().any(|(_, r)| matches!(r, Recipe::Build(_))) {
            Some(self.prepare_slot(repo, work)?)
        } else {
            None
        };
        let mut slot = false;
        let mut why = Vec::new();
        for (name, recipe) in recipes {
            if !matches!(recipe, Recipe::Build(_)) {
                slot = true;
                why.push(format!("{name} runs on a fetched commit"));
                continue;
            }
            if work.abandoned() {
                return Err("the request was abandoned".into());
            }
            let key = Strikes::key(repo, head, name, recipe);
            let _admitted = match self.strikes.admit(&key, head) {
                Ok(admitted) => admitted,
                Err(spent) => {
                    slot = true;
                    why.push(format!("{name}: {spent}"));
                    continue;
                }
            };
            let spec = Spec {
                mode: Mode::Prepare,
                repo: repo.into(),
                head: head.into(),
                tree: tree.into(),
                check: name.clone(),
                recipe: recipe.clone(),
            };
            let id = run_id();
            match self.run(&id, &spec, work) {
                // Ready is no verdict: only a proof's clears the count.
                Ok(Ran {
                    ended: Ended::Exited(PASSED),
                    ..
                }) => {
                    self.remove_run(&id);
                    why.push(format!("{name} is built already"));
                }
                Ok(Ran {
                    ended: Ended::Exited(FAILED),
                    ..
                }) => {
                    self.remove_run(&id);
                    slot = true;
                    why.push(format!("{name}'s inputs are built"));
                }
                // A prepare that fails is ready all the same: the proof
                // decides, with a verdict if the PR's at fault, and none
                // if the machine is. Asking again would only fail again.
                Ok(ran) => {
                    self.strike_and_remove(&key, &id, ran.said.as_deref());
                    slot = true;
                    why.push(format!("{}; the proof decides", ran.broke(name)));
                }
                Err(err) if work.abandoned() => {
                    self.remove_run(&id);
                    return Err(err);
                }
                // A run that never got as far as an end is no verdict
                // either: ready all the same, and counted.
                Err(err) => {
                    self.strike_and_remove(&key, &id, Some(&err));
                    slot = true;
                    why.push(format!("{name}: {err}; the proof decides"));
                }
            }
        }
        Ok(Answer::Prepare {
            ready: true,
            slot,
            why: why.join("; "),
        })
    }
}

/// How a run's unit ended, the digest of its log, and its worker's own
/// last word.
struct Ran {
    ended: Ended,
    log: String,
    said: Option<String>,
}

impl Ran {
    /// Why `check`'s run gave no verdict, nor anything ready: how it
    /// ended, and what its worker last said of it, which is the reason
    /// when the worker said it broke.
    fn broke(&self, check: &str) -> String {
        let said = self.said.as_deref();
        match (&self.ended, said) {
            (Ended::Exited(code), Some(said)) => {
                format!("{check}: its worker broke (exit {code}): {said}")
            }
            (Ended::Exited(code), None) => {
                format!("{check}: its worker broke (exit {code}), saying nothing of why")
            }
            (Ended::Broke(why), Some(said)) => format!("{check}: {why}; it last said: {said}"),
            (Ended::Broke(why), None) => format!("{check}: {why}"),
        }
    }
}

/// How much of a run's own words a reason carries, in characters.
const SAID: usize = 240;

/// The worker's own last word in its log at `path`: its last
/// `burrow-proof:` line, as one line of at most [`SAID`] characters, with
/// no control characters and no word naming anything under the
/// producer's `state`. It's the PR's own code's output, which the flow
/// posts on the PR, and the machine's paths are no part of it.
pub fn said(path: &Path, state: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(1 << 16)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text
        .lines()
        .filter_map(|l| l.strip_prefix("burrow-proof: "))
        .map(str::trim)
        .rfind(|l| !l.is_empty())?;
    let state = state.to_string_lossy();
    let words: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .map(|w| if w.contains(&*state) { "…" } else { w })
        .collect();
    let line = words.join(" ");
    Some(if line.chars().count() > SAID {
        line.chars().take(SAID - 1).chain(['…']).collect()
    } else {
        line
    })
}

/// Run folder file recording the `Records` entry id before publication.
const RECORD: &str = "record";

/// Run folder file storing the durable monotonic event timestamp (ns since
/// `UNIX_EPOCH`) for startup reconciliation ordering.
const EVENT: &str = "event";

fn try_write_event_stamp(run_dir: &Path, stamp: u128) -> Result<(), String> {
    let path = run_dir.join(EVENT);
    burrow_process::durable::write_private(&path, stamp.to_string().as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn write_event_stamp(run_dir: &Path, stamp: u128) {
    if !run_dir.is_dir() {
        return;
    }
    if let Err(e) = try_write_event_stamp(run_dir, stamp) {
        eprintln!("burrow-proof: failed to persist event time: {e}");
    }
}

fn run_event_time(path: &Path) -> Option<u128> {
    if let Ok(raw) = fs::read_to_string(path.join(EVENT))
        && let Ok(ns) = raw.trim().parse::<u128>()
    {
        return Some(ns);
    }
    for candidate in [path.join(RECORD), path.join(crate::LOG), path.join(SPEC)] {
        if let Ok(t) = fs::metadata(candidate).and_then(|m| m.modified())
            && let Ok(d) = t.duration_since(UNIX_EPOCH)
        {
            return Some(d.as_nanos());
        }
    }
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
}

fn run_record_published(
    run_dir: &Path,
    is_published: &dyn Fn(&str) -> std::io::Result<bool>,
) -> Result<bool, String> {
    let path = run_dir.join(RECORD);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let rec_id = raw.trim();
    if rec_id.is_empty() {
        return Err(format!("{}: empty record id", path.display()));
    }
    is_published(rec_id).map_err(|e| format!("record {rec_id}: {e}"))
}

fn read_spec_required(run_dir: &Path) -> Result<Spec, String> {
    let path = run_dir.join(SPEC);
    let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice::<Spec>(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_spec_optional(run_dir: &Path) -> Result<Option<Spec>, String> {
    let path = run_dir.join(SPEC);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    serde_json::from_slice::<Spec>(&bytes)
        .map(Some)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// OWNER/REPO, as GitHub names them.
fn named(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let plain = |p: &str| {
        !p.is_empty()
            && !p.starts_with('.')
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    matches!((parts.next(), parts.next(), parts.next()), (Some(o), Some(r), None) if plain(o) && plain(r))
}

/// A commit's or tree's full id, as git writes it.
fn id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Run `id`'s folder on `cfg`, laid out for its worker, which sees nothing
/// else of the producer's: its spec, its log (empty, for the worker to
/// write), and its own copy of `mirror`, hard links of its objects, as the
/// one repo it reads. Only the producer writes the folder itself.
pub fn lay(cfg: Bench, mirror: &Path, id: &str, spec: &Spec) -> Result<(), String> {
    let dir = cfg.run(id);
    let at = |e: std::io::Error, path: &Path| format!("{}: {e}", path.display());
    fs::DirBuilder::new()
        .mode(0o750)
        .create(&dir)
        .map_err(|e| at(e, &dir))?;
    let path = dir.join(SPEC);
    let staging = dir.join(format!(".{SPEC}.tmp"));
    let spec_bytes = serde_json::to_vec(spec).map_err(|e| e.to_string())?;
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
            .map_err(|e| at(e, &staging))?;
        file.set_permissions(fs::Permissions::from_mode(0o640))
            .and_then(|()| file.write_all(&spec_bytes))
            .and_then(|()| file.sync_all())
            .map_err(|e| at(e, &staging))?;
    }
    fs::rename(&staging, &path).map_err(|e| at(e, &path))?;
    fs::File::open(&dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| at(e, &dir))?;
    if let Some(runs) = dir.parent() {
        fs::File::open(runs)
            .and_then(|d| d.sync_all())
            .map_err(|e| at(e, runs))?;
    }
    let log = cfg.log(id);
    fs::write(&log, b"")
        .and_then(|()| fs::set_permissions(&log, fs::Permissions::from_mode(0o660)))
        .map_err(|e| at(e, &log))?;
    let out = Command::new(cfg.git)
        .args(["clone", "-q", "--mirror", "--local"])
        .arg(mirror)
        .arg(cfg.repo(id))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "its copy of the mirror: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// The digest of the log at `path`, as Conary's receipt digest is
/// (`flow::receipt_digest`), however long the log.
pub fn digest(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hash.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
