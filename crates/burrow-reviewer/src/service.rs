//! Queueing, live role resolution, pause-aware scheduling, crash recovery, and
//! worker execution for `burrow-reviewer serve` and `burrow-reviewer ask`.

use crate::brief::{Earlier, Look, Pass, brief_pass};
use crate::config::{Config, EngineConfig, FlowAccounts, is_sha, pr_key};
use crate::github;
use crate::post;
use crate::publish::{self, Decision, Outcome, PendingPost};
use crate::route::{self, Refusals, ResolvedRole};
use crate::snapshot;
pub use crate::socket::{ASK_TIMEOUT, AskReply, AskRequest, ask_client, bind_socket};
use crate::socket::{IO_TIMEOUT, read_bounded_line, send_reply};
use crate::worker::{ANSWER, EXIT_REFUSED_USAGE, GATE, Looked, SPEC, Spec, TREE};
use burrow_github::{Api, repo_name};
use burrow_process::durable::write_private;
use burrow_producer::egress::{Dial, Gate};
use burrow_producer::serve::{Controller, Gate as PipelineGate, Work};
use burrow_producer::units::{Ended, Units, run_id};
use burrow_settings::pipeline::Layer;
use regex::Regex;
use rustix::net::sockopt::socket_peercred;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const IDLE_POLL: Duration = Duration::from_millis(200);
const PAUSE_POLL: Duration = Duration::from_millis(50);

/// Factory creating fresh bounded `burrow-github::Api` clients on demand.
pub type ApiFactory = Arc<dyn Fn() -> Box<dyn Api> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueuedAsk {
    id: String,
    repo: String,
    pr: u64,
    head: String,
    round: u64,
    #[serde(default)]
    since: Option<String>,
    priority: u8,
    enqueued_ns: u64,
}

impl QueuedAsk {
    fn matches(&self, req: &AskRequest) -> bool {
        self.repo.eq_ignore_ascii_case(&req.repo)
            && self.pr == req.pr
            && self.head == req.head
            && self.round == req.round
            && self.since == req.since
    }
}

struct RunningLook {
    head: String,
    round: u64,
    since: Option<String>,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct QueueState {
    pending: Vec<QueuedAsk>,
    running: BTreeMap<String, RunningLook>,
}

impl QueueState {
    fn take_next(&mut self, admit: impl Fn(&str) -> bool) -> Option<(QueuedAsk, Arc<AtomicBool>)> {
        let idx = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, q)| !self.running.contains_key(&pr_key(&q.repo, q.pr)) && admit(&q.repo))
            .min_by_key(|(_, q)| (q.priority, q.enqueued_ns))
            .map(|(i, _)| i)?;
        let ask = self.pending.swap_remove(idx);
        let cancel = Arc::new(AtomicBool::new(false));
        self.running.insert(
            pr_key(&ask.repo, ask.pr),
            RunningLook {
                head: ask.head.clone(),
                round: ask.round,
                since: ask.since.clone(),
                cancel: cancel.clone(),
            },
        );
        Some((ask, cancel))
    }
}

enum ExecuteOutcome {
    Done,
    Parked,
}

enum LookLoopOutcome {
    Done,
    Parked,
    Answered(String, crate::answer::Answer),
}

enum UnitError {
    UsageRefused(String),
    Failed(String),
}

/// Asynchronous two-pass reviewer daemon with priority scheduling and worker pool.
pub struct Service {
    cfg: Config,
    api: ApiFactory,
    units: BTreeMap<String, Box<dyn Units>>,
    dial: Dial,
    skip_paths: Vec<Regex>,
    controller: Controller,
    gate: PipelineGate,
    refusals: Refusals,
    queue: Mutex<QueueState>,
    deferred_lock: Mutex<()>,
    has_deferred_posts: AtomicBool,
    wake: Condvar,
    shutdown: AtomicBool,
    seq: AtomicU64,
}

impl Service {
    /// Construct the service using `Controller::named(&cfg.controller)`.
    pub fn new(
        cfg: Config,
        api: ApiFactory,
        units: BTreeMap<String, Box<dyn Units>>,
        dial: Dial,
    ) -> Result<Self, String> {
        let controller = Controller::named(&cfg.controller)?;
        Self::with_controller(cfg, api, units, dial, controller)
    }

    /// Construct the service with an explicit [`Controller`] (used in tests).
    pub fn with_controller(
        cfg: Config,
        api: ApiFactory,
        units: BTreeMap<String, Box<dyn Units>>,
        dial: Dial,
        controller: Controller,
    ) -> Result<Self, String> {
        let skip_paths = snapshot::compile_skip_paths(&cfg.skip_paths)?;
        for sub in ["git", "looks", "queue", "posting"] {
            let dir = cfg.state.join(sub);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o750)
                .create(&dir)
                .map_err(|e| format!("create {}: {e}", dir.display()))?;
        }
        let gate = PipelineGate {
            pipeline: cfg.pipeline.clone(),
            layer: Layer::Review,
        };
        Ok(Self {
            cfg,
            api,
            units,
            dial,
            skip_paths,
            controller,
            gate,
            refusals: Refusals::default(),
            queue: Mutex::new(QueueState::default()),
            deferred_lock: Mutex::new(()),
            has_deferred_posts: AtomicBool::new(false),
            wake: Condvar::new(),
            shutdown: AtomicBool::new(false),
            seq: AtomicU64::new(0),
        })
    }

    fn repo_permitted(&self, repo: &str) -> Result<bool, String> {
        Ok(self.cfg.settings.decision(repo)?.permitted)
    }

    fn can_work_on(&self, repo: &str) -> bool {
        self.gate.admit().is_ok() && self.repo_permitted(repo).unwrap_or(false)
    }

    fn pending_post_decision(&self, repo: &str, pr: u64) -> Decision {
        if self.shutdown.load(Ordering::SeqCst) {
            return Decision::Cancelled;
        }
        let key = pr_key(repo, pr);
        let state = self.queue.lock().unwrap();
        if state.running.contains_key(&key)
            || state.pending.iter().any(|q| pr_key(&q.repo, q.pr) == key)
        {
            return Decision::Cancelled;
        }
        drop(state);
        if !self.can_work_on(repo) {
            Decision::Paused
        } else {
            Decision::Proceed
        }
    }

    /// Recover after restart: stop stray look units, wipe old look workspaces,
    /// settle leftover durable `posting/*.json` files idempotently, and reload
    /// leftover `queue/*.json` entries (newest per PR, skipping deferred posts).
    pub fn reconcile(&self) -> Result<(), String> {
        for units in self.units.values() {
            for id in units.loaded()? {
                units.stop(&id)?;
            }
        }
        let looks_dir = self.cfg.state.join("looks");
        for entry in
            fs::read_dir(&looks_dir).map_err(|e| format!("{}: {e}", looks_dir.display()))?
        {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }

        let deferred_queue_ids = self.settle_pending_posts()?;
        self.reload_queue(&deferred_queue_ids)?;
        self.wake.notify_all();
        Ok(())
    }

    fn settle_pending_posts(&self) -> Result<BTreeSet<String>, String> {
        let _guard = self.deferred_lock.lock().unwrap();
        let dir = self.cfg.state.join("posting");
        let mut files: Vec<PathBuf> = fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        files.sort();
        let mut deferred_queue_ids = BTreeSet::new();
        let mut any_deferred = false;

        for path in files {
            let pending = match PendingPost::read(&path) {
                Ok(p) => p,
                Err(why) => {
                    eprintln!("burrow-reviewer: unreadable pending post {why}");
                    any_deferred = true;
                    continue;
                }
            };
            if !self.can_work_on(&pending.repo) {
                any_deferred = true;
                if let Some(qid) = &pending.queue_id {
                    deferred_queue_ids.insert(qid.clone());
                }
                continue;
            }
            let mut api = (self.api)();
            match publish::publish_pending(&mut *api, &pending, &|| {
                self.pending_post_decision(&pending.repo, pending.pr)
            }) {
                Ok(Outcome::Posted | Outcome::Withdrawn(_)) => {
                    let _ = fs::remove_file(&path);
                    if let Some(qid) = &pending.queue_id {
                        let _ = fs::remove_file(self.queue_path(qid));
                    }
                }
                Ok(Outcome::Deferred) => {
                    any_deferred = true;
                    if let Some(qid) = &pending.queue_id {
                        deferred_queue_ids.insert(qid.clone());
                    }
                }
                Err(why) => {
                    eprintln!("burrow-reviewer: pending post recovery deferred: {why}");
                    any_deferred = true;
                    if let Some(qid) = &pending.queue_id {
                        deferred_queue_ids.insert(qid.clone());
                    }
                }
            }
        }
        self.has_deferred_posts
            .store(any_deferred, Ordering::SeqCst);
        Ok(deferred_queue_ids)
    }

    fn try_settle_deferred(&self) {
        if let Err(why) = self.settle_pending_posts() {
            eprintln!("burrow-reviewer: deferred post settle failed: {why}");
        }
    }

    fn reload_queue(&self, skip_queue_ids: &BTreeSet<String>) -> Result<(), String> {
        let dir = self.cfg.state.join("queue");
        let mut by_pr: BTreeMap<String, (QueuedAsk, PathBuf)> = BTreeMap::new();
        for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else { continue };
            let Ok(ask) = serde_json::from_slice::<QueuedAsk>(&bytes) else {
                let _ = fs::remove_file(&path);
                continue;
            };
            if skip_queue_ids.contains(&ask.id) {
                continue;
            }
            let key = pr_key(&ask.repo, ask.pr);
            if let Some((prev, prev_path)) = by_pr.get(&key) {
                if (ask.enqueued_ns, &ask.id) > (prev.enqueued_ns, &prev.id) {
                    let _ = fs::remove_file(prev_path);
                    by_pr.insert(key, (ask, path));
                } else {
                    let _ = fs::remove_file(&path);
                }
            } else {
                by_pr.insert(key, (ask, path));
            }
        }
        let mut state = self.queue.lock().unwrap();
        state.pending = by_pr.into_values().map(|(q, _)| q).collect();
        Ok(())
    }

    /// Validate and enqueue a review ask, deduplicating identical requests and
    /// cancelling superseded running looks for the same PR.
    pub fn enqueue(&self, req: AskRequest) -> AskReply {
        if let Err(why) = self.validate_ask(&req) {
            return AskReply::err(why);
        }
        let key = pr_key(&req.repo, req.pr);
        let mut state = self.queue.lock().unwrap();

        if state
            .pending
            .iter()
            .any(|q| pr_key(&q.repo, q.pr) == key && q.matches(&req))
        {
            return AskReply::ok("already queued");
        }
        if let Some(run) = state.running.get(&key) {
            if run.head == req.head && run.round == req.round && run.since == req.since {
                return AskReply::ok("already running");
            }
            run.cancel.store(true, Ordering::SeqCst);
        }

        let mut i = 0;
        while i < state.pending.len() {
            if pr_key(&state.pending[i].repo, state.pending[i].pr) == key {
                let old = state.pending.swap_remove(i);
                let _ = fs::remove_file(self.queue_path(&old.id));
            } else {
                i += 1;
            }
        }

        let id = self.next_hex_id();
        let queued = QueuedAsk {
            id: id.clone(),
            repo: req.repo.clone(),
            pr: req.pr,
            head: req.head,
            round: req.round,
            since: req.since,
            priority: self.cfg.priority(&req.repo),
            enqueued_ns: now_ns(),
        };
        let bytes = match serde_json::to_vec(&queued) {
            Ok(b) => b,
            Err(e) => return AskReply::err(format!("encode queue entry: {e}")),
        };
        if let Err(e) = write_private(self.queue_path(&id), bytes) {
            return AskReply::err(format!("persist queue entry: {e}"));
        }
        state.pending.push(queued);
        self.wake.notify_one();
        AskReply::ok("queued")
    }

    fn validate_ask(&self, req: &AskRequest) -> Result<(), String> {
        self.gate.admit()?;
        if !self.cfg.covers(&req.repo) {
            return Err(format!("{} is not configured for machine review", req.repo));
        }
        if !repo_name(&req.repo) {
            return Err(format!("invalid repository name {:?}", req.repo));
        }
        if req.pr == 0 {
            return Err("pr number must be positive".into());
        }
        if !is_sha(&req.head) {
            return Err(format!("invalid head commit {:?}", req.head));
        }
        if req.round == 0 {
            return Err("review round must be at least 1".into());
        }
        if let Some(since) = &req.since
            && !is_sha(since)
        {
            return Err(format!("invalid since commit {:?}", since));
        }
        if !self.repo_permitted(&req.repo)? {
            return Err(format!("{} is paused in settings", req.repo));
        }
        FlowAccounts::read(&self.cfg.flow, &req.repo, self.cfg.account_id)?;
        Ok(())
    }

    /// Resolve the live role route for `repo` fresh from settings, honoring
    /// configured `over PCT ENGINE` fallbacks, meters, holds, and valid offers.
    pub fn resolve_role(&self, repo: &str) -> Result<ResolvedRole, String> {
        route::resolve_initial(&self.cfg, &self.units, &self.refusals, repo, now_secs())
    }

    /// Reconcile, start the worker pool, bind `cfg.socket`, and serve until stopped.
    pub fn run(self: &Arc<Self>) -> Result<(), String> {
        self.gate.admit()?;
        self.reconcile()?;
        let listener = bind_socket(&self.cfg.socket)
            .map_err(|e| format!("{}: {e}", self.cfg.socket.display()))?;
        let workers = self.spawn_workers();
        let accept_res = self.accept_loop(&listener);
        self.stop();
        for w in workers {
            let _ = w.join();
        }
        accept_res
    }

    /// Spawn worker threads (exposed for integration tests).
    pub fn spawn_workers(self: &Arc<Self>) -> Vec<thread::JoinHandle<()>> {
        (0..self.cfg.parallel)
            .map(|_| {
                let svc = Arc::clone(self);
                thread::spawn(move || svc.worker_loop())
            })
            .collect()
    }

    /// Signal workers and listener loop to stop and cancel running looks.
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let state = self.queue.lock().unwrap();
        for r in state.running.values() {
            r.cancel.store(true, Ordering::SeqCst);
        }
        self.wake.notify_all();
    }

    /// Handle a single accepted Unix socket stream with controller peer check.
    pub fn handle_connection(&self, mut stream: UnixStream) {
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let uid = match socket_peercred(&stream) {
            Ok(c) => c.uid.as_raw(),
            Err(e) => {
                send_reply(&mut stream, &AskReply::err(format!("peer cred error: {e}")));
                return;
            }
        };
        if uid != self.controller.uid() {
            send_reply(
                &mut stream,
                &AskReply::err(format!(
                    "only the flow's controller may ask (uid {uid} rejected)"
                )),
            );
            return;
        }
        let line = match read_bounded_line(&stream) {
            Ok(Some(l)) => l,
            Ok(None) => return,
            Err(why) => {
                send_reply(&mut stream, &AskReply::err(why));
                return;
            }
        };
        let reply = match serde_json::from_str::<AskRequest>(&line) {
            Ok(req) => self.enqueue(req),
            Err(e) => AskReply::err(format!("invalid ask JSON: {e}")),
        };
        send_reply(&mut stream, &reply);
    }

    fn accept_loop(&self, listener: &UnixListener) -> Result<(), String> {
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking: {e}"))?;
        while !self.shutdown.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => self.handle_connection(stream),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("accept: {e}")),
            }
        }
        Ok(())
    }

    fn worker_loop(self: &Arc<Self>) {
        loop {
            let (ask, cancel) = {
                let mut state = self.queue.lock().unwrap();
                loop {
                    if self.shutdown.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(work) = state.take_next(|repo| self.can_work_on(repo)) {
                        break work;
                    }
                    if state.pending.is_empty() && !self.has_deferred_posts.load(Ordering::SeqCst) {
                        state = self.wake.wait(state).unwrap();
                    } else {
                        let (next, _) = self.wake.wait_timeout(state, IDLE_POLL).unwrap();
                        state = next;
                        if self.has_deferred_posts.load(Ordering::SeqCst)
                            && !self.shutdown.load(Ordering::SeqCst)
                        {
                            drop(state);
                            self.try_settle_deferred();
                            state = self.queue.lock().unwrap();
                        }
                    }
                }
            };
            let key = pr_key(&ask.repo, ask.pr);
            let outcome = self.execute_ask(&ask, &cancel);
            let mut state = self.queue.lock().unwrap();
            state.running.remove(&key);
            match outcome {
                Ok(ExecuteOutcome::Parked) => {
                    if !state.pending.iter().any(|q| pr_key(&q.repo, q.pr) == key) {
                        state.pending.push(ask);
                    } else {
                        let _ = fs::remove_file(self.queue_path(&ask.id));
                    }
                }
                Ok(ExecuteOutcome::Done) => {
                    let _ = fs::remove_file(self.queue_path(&ask.id));
                }
                Err(why) => {
                    eprintln!("burrow-reviewer: {}#{}: {why}", ask.repo, ask.pr);
                    let _ = fs::remove_file(self.queue_path(&ask.id));
                }
            }
            self.wake.notify_all();
        }
    }

    fn execute_ask(
        self: &Arc<Self>,
        ask: &QueuedAsk,
        cancel: &Arc<AtomicBool>,
    ) -> Result<ExecuteOutcome, String> {
        if !self.can_work_on(&ask.repo) {
            return Ok(ExecuteOutcome::Parked);
        }
        let accounts = FlowAccounts::read(&self.cfg.flow, &ask.repo, self.cfg.account_id)?;
        let resolved = self.resolve_role(&ask.repo)?;
        if cancel.load(Ordering::SeqCst) {
            return Ok(ExecuteOutcome::Done);
        }

        let mut api = (self.api)();
        let pull = github::read_pull(&mut *api, &ask.repo, ask.pr)?;
        if !pull.open || pull.head_sha != ask.head {
            return Ok(ExecuteOutcome::Done);
        }
        let files = github::read_files(&mut *api, &ask.repo, ask.pr)?;
        let earlier = github::read_earlier_threads(&mut *api, &ask.repo, ask.pr, &accounts)?;
        drop(api);

        let (look_id, answer) =
            match self.run_snapshot_and_look(ask, resolved, &pull, &earlier, cancel)? {
                LookLoopOutcome::Parked => return Ok(ExecuteOutcome::Parked),
                LookLoopOutcome::Done => return Ok(ExecuteOutcome::Done),
                LookLoopOutcome::Answered(id, ans) => (id, ans),
            };
        self.publish_look(ask, look_id, answer, &files, cancel)
    }

    fn run_snapshot_and_look(
        self: &Arc<Self>,
        ask: &QueuedAsk,
        mut resolved: ResolvedRole,
        pull: &github::Pull,
        earlier: &[github::OwnedEarlier],
        cancel: &Arc<AtomicBool>,
    ) -> Result<LookLoopOutcome, String> {
        let mut look_id = self.next_hex_id();
        let mut dir = self.cfg.look(&look_id);
        let mut _look_cleanup = RemoveDirOnDrop(Some(dir.clone()));
        fs::DirBuilder::new()
            .mode(0o750)
            .create(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;

        let paused = Arc::new(AtomicBool::new(false));
        let watcher = PauseWatcher::start(
            Arc::clone(self),
            ask.repo.clone(),
            cancel.clone(),
            paused.clone(),
        );

        let tree = dir.join(TREE);
        let snap_res = snapshot::prepare(
            &snapshot::Request {
                git: &self.cfg.git,
                github: &self.cfg.github,
                repo: &ask.repo,
                pr: ask.pr,
                base_ref: &pull.base_ref,
                base_sha: &pull.base_sha,
                head_sha: &ask.head,
                since_sha: ask.since.as_deref(),
                look_id: &look_id,
                mirror: &self.cfg.mirror(&ask.repo),
                mirror_lock: &self.cfg.mirror_lock(&ask.repo),
                skip_paths: &self.skip_paths,
                tree: &tree,
            },
            &|| cancel.load(Ordering::SeqCst) || self.shutdown.load(Ordering::SeqCst),
        );
        if paused.load(Ordering::SeqCst) {
            return Ok(LookLoopOutcome::Parked);
        }
        let snap = snap_res?;

        let prompt = build_prompt(&self.cfg.owner, ask, pull, &snap, earlier);
        let mut tried: Vec<String> = Vec::new();
        loop {
            let spec = Spec {
                engine: resolved.engine.clone(),
                repo: ask.repo.clone(),
                prompt: prompt.clone(),
                model: resolved.model.clone(),
                effort: resolved.effort.clone(),
            };
            write_mode(&dir.join(SPEC), &serde_json::to_vec(&spec).unwrap(), 0o640)?;
            write_mode(&dir.join(ANSWER), b"", 0o660)?;

            let looked_res = self.run_unit(&look_id, &dir, &resolved.config, &spec, cancel);
            if paused.load(Ordering::SeqCst) {
                return Ok(LookLoopOutcome::Parked);
            }
            if cancel.load(Ordering::SeqCst) {
                return Ok(LookLoopOutcome::Done);
            }
            match looked_res {
                Ok(looked) => {
                    validate_looked_model(&resolved, &looked)?;
                    self.refusals.clear(&resolved.engine);
                    drop(watcher);
                    return Ok(LookLoopOutcome::Answered(look_id, looked.answer));
                }
                Err(UnitError::UsageRefused(why)) => {
                    self.refusals.record(&resolved.engine, now_secs());
                    tried.push(resolved.engine.clone());
                    let Some(next) = route::resolve_fallback(
                        &self.cfg,
                        &self.units,
                        &self.refusals,
                        &ask.repo,
                        &tried,
                        now_secs(),
                    )?
                    else {
                        return Err(why);
                    };
                    (look_id, _look_cleanup) = self.move_tree_to_new_look(&dir)?;
                    dir = self.cfg.look(&look_id);
                    resolved = next;
                }
                Err(UnitError::Failed(why)) => return Err(why),
            }
        }
    }

    fn move_tree_to_new_look(&self, old_dir: &Path) -> Result<(String, RemoveDirOnDrop), String> {
        let next_id = self.next_hex_id();
        let next_dir = self.cfg.look(&next_id);
        let cleanup = RemoveDirOnDrop(Some(next_dir.clone()));
        fs::DirBuilder::new()
            .mode(0o750)
            .create(&next_dir)
            .map_err(|e| format!("{}: {e}", next_dir.display()))?;
        fs::rename(old_dir.join(TREE), next_dir.join(TREE))
            .map_err(|e| format!("move look tree to fallback {}: {e}", next_dir.display()))?;
        Ok((next_id, cleanup))
    }

    fn cancelled(&self, cancel: &AtomicBool) -> bool {
        cancel.load(Ordering::SeqCst) || self.shutdown.load(Ordering::SeqCst)
    }

    fn publish_look(
        &self,
        ask: &QueuedAsk,
        look_id: String,
        answer: crate::answer::Answer,
        files: &[crate::files::File],
        cancel: &AtomicBool,
    ) -> Result<ExecuteOutcome, String> {
        if self.cancelled(cancel) {
            return Ok(ExecuteOutcome::Done);
        }
        let plan = post::plan(&ask.head, &answer, files)
            .map_err(|u| format!("unplanned answer: {u:?}"))?;

        let mut api = (self.api)();
        let pull_now = github::read_pull(&mut *api, &ask.repo, ask.pr)?;
        if !pull_now.open || pull_now.head_sha != ask.head {
            return Ok(ExecuteOutcome::Done);
        }
        let (before_review_id, before_comment_id) =
            github::latest_ids(&mut *api, &ask.repo, ask.pr)?;
        if self.cancelled(cancel) {
            return Ok(ExecuteOutcome::Done);
        }
        if !self.can_work_on(&ask.repo) {
            return Ok(ExecuteOutcome::Parked);
        }

        let pending = PendingPost {
            id: look_id,
            queue_id: Some(ask.id.clone()),
            repo: ask.repo.clone(),
            pr: ask.pr,
            head: ask.head.clone(),
            account_id: self.cfg.account_id,
            plan,
            before_review_id,
            before_comment_id,
        };
        let pending_path = pending.write(&self.cfg.state.join("posting"))?;
        let _ = fs::remove_file(self.queue_path(&ask.id));
        if self.cancelled(cancel) {
            let _ = fs::remove_file(&pending_path);
            return Ok(ExecuteOutcome::Done);
        }
        if !self.can_work_on(&ask.repo) {
            self.has_deferred_posts.store(true, Ordering::SeqCst);
            return Ok(ExecuteOutcome::Done);
        }
        match publish::publish_pending(&mut *api, &pending, &|| {
            if self.cancelled(cancel) {
                Decision::Cancelled
            } else if !self.can_work_on(&ask.repo) {
                Decision::Paused
            } else {
                Decision::Proceed
            }
        }) {
            Ok(Outcome::Posted | Outcome::Withdrawn(_)) => {
                let _ = fs::remove_file(pending_path);
                Ok(ExecuteOutcome::Done)
            }
            Ok(Outcome::Deferred) => {
                self.has_deferred_posts.store(true, Ordering::SeqCst);
                Ok(ExecuteOutcome::Done)
            }
            Err(why) => {
                self.has_deferred_posts.store(true, Ordering::SeqCst);
                Err(format!("publish deferred: {why}"))
            }
        }
    }

    fn run_unit(
        &self,
        look_id: &str,
        dir: &Path,
        eng_cfg: &EngineConfig,
        spec: &Spec,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Looked, UnitError> {
        let units = self
            .units
            .get(&spec.engine)
            .ok_or_else(|| UnitError::Failed(format!("missing look units for {}", spec.engine)))?;
        let gate = Gate::open(&dir.join(GATE), &eng_cfg.hosts, self.dial.clone())
            .map_err(|e| UnitError::Failed(format!("open gate: {e}")))?;
        let until = Instant::now() + Duration::from_secs(self.cfg.timeout + 60);
        let ended = units.run(look_id, &Work::with_flag(cancel.clone()), until);
        drop(gate);
        let stopped = units.stop(look_id);
        let said = fs::read(dir.join(ANSWER));
        match ended.map_err(UnitError::Failed)? {
            Ended::Exited(0) => {}
            Ended::Exited(code) if code == EXIT_REFUSED_USAGE => {
                let _ = stopped;
                return Err(UnitError::UsageRefused(format!(
                    "look unit exited {code} (usage refused)"
                )));
            }
            Ended::Exited(n) => return Err(UnitError::Failed(format!("look unit exited {n}"))),
            Ended::Broke(why) => return Err(UnitError::Failed(format!("look unit broke: {why}"))),
        }
        stopped.map_err(|e| UnitError::Failed(format!("look stop: {e}")))?;
        let bytes = said.map_err(|e| UnitError::Failed(format!("read answer: {e}")))?;
        Looked::read(&bytes).map_err(UnitError::Failed)
    }

    fn queue_path(&self, id: &str) -> PathBuf {
        self.cfg.state.join("queue").join(format!("{id}.json"))
    }

    fn next_hex_id(&self) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("{}{:04x}", run_id(), n & 0xffff)
    }
}

struct PauseWatcher {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl PauseWatcher {
    fn start(
        svc: Arc<Service>,
        repo: String,
        cancel: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
    ) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            loop {
                let guard = stop_bg.0.lock().unwrap();
                if *guard {
                    break;
                }
                let (guard, _) = stop_bg.1.wait_timeout(guard, PAUSE_POLL).unwrap();
                if *guard {
                    break;
                }
                drop(guard);
                if !svc.can_work_on(&repo) {
                    paused.store(true, Ordering::SeqCst);
                    cancel.store(true, Ordering::SeqCst);
                    break;
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for PauseWatcher {
    fn drop(&mut self) {
        *self.stop.0.lock().unwrap() = true;
        self.stop.1.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn build_prompt(
    owner: &str,
    ask: &QueuedAsk,
    pull: &github::Pull,
    snap: &snapshot::Snapshot,
    earlier: &[github::OwnedEarlier],
) -> String {
    let reply_slices: Vec<Vec<&str>> = earlier
        .iter()
        .map(|e| e.replies.iter().map(String::as_str).collect())
        .collect();
    let earlier_refs: Vec<Earlier<'_>> = earlier
        .iter()
        .zip(&reply_slices)
        .map(|(e, r)| Earlier {
            path: &e.path,
            line: e.line,
            said: &e.said,
            replies: r,
        })
        .collect();
    let pass = match ask.since.as_deref() {
        Some(s) if s == ask.head => Pass::CheckFix {
            since: s,
            has_fix_diff: false,
        },
        Some(s) if snap.has_fix_diff => Pass::CheckFix {
            since: s,
            has_fix_diff: true,
        },
        _ => Pass::Full,
    };
    let (repo_owner, _repo_name) = ask.repo.split_once('/').unwrap_or((owner, &ask.repo));
    brief_pass(
        &Look {
            owner: if owner.trim().is_empty() {
                repo_owner
            } else {
                owner
            },
            repo: &ask.repo,
            number: ask.pr,
            title: &pull.title,
            base: &pull.base_ref,
            body: &pull.body,
            rules: &snap.rules,
            house: &snap.house,
            secret: &snap.secret,
            earlier: &earlier_refs,
        },
        pass,
    )
}

fn write_mode(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    fs::write(path, bytes)
        .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(mode)))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn validate_looked_model(resolved: &ResolvedRole, looked: &Looked) -> Result<(), String> {
    let valid_model = match resolved.model.as_deref() {
        Some(expected) => looked.model.as_deref() == Some(expected),
        None => looked
            .model
            .as_deref()
            .is_none_or(|m| !m.trim().is_empty() && burrow_settings::roles::plain(m)),
    };
    if looked.engine != resolved.engine || !valid_model {
        return Err(format!(
            "look answered as {}/{:?} instead of {}/{:?}",
            looked.engine, looked.model, resolved.engine, resolved.model
        ));
    }
    Ok(())
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64
}

struct RemoveDirOnDrop(Option<PathBuf>);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
