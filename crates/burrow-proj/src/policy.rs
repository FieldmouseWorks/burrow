//! Durable repository identity and vacating. A pause is a parked job, never a
//! stop: its brief, session, scratch, question and awaits remain its own.
use crate::record::{JobFile, TurnFile};
use crate::wait::{Facts, Rule, Wait};
use crate::{config::Config, job::Job, now, read, swap, systemd};
use burrow_settings::pipeline::{Layer, Level};
use burrow_settings::registry::{self, Class};
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "repo", rename_all = "camelCase")]
pub enum Identity {
    Repository(String),
    Local,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Manual,
    Sorting,
    Automated,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Admission {
    identity: Identity,
    kind: Kind,
    agent: Option<String>,
    /// The pipeline layer its automated work is in: `jobs` unless its
    /// starter said (`proj run --layer`, the fix broker's `proofs`). One
    /// bound before layers were kept is `jobs`.
    #[serde(default = "jobs")]
    layer: Layer,
}

fn jobs() -> Layer {
    Layer::Jobs
}

pub(crate) fn path(job: &Job, name: &str) -> std::path::PathBuf {
    crate::ask::host_path(job, &format!("policy-{name}"))
}
pub fn bind(job: &Job, identity: Identity, kind: Kind) -> Result<(), String> {
    bind_in(job, identity, kind, Layer::Jobs)
}

/// [`bind`], its automated work in `layer`.
pub fn bind_in(job: &Job, identity: Identity, kind: Kind, layer: Layer) -> Result<(), String> {
    crate::ask::ensure(job)?;
    let record = Admission {
        identity,
        kind,
        agent: crate::job::Request::load(job)?.agent,
        layer,
    };
    swap(
        &path(job, "admission"),
        &serde_json::to_string(&record).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}
/// The kind of work a job of ROLE is, with whether the machine started it
/// (INBOX: the inbox, a usage kind, or a parent job's automation). A role
/// of the registry's manual class names none: its starter decides.
pub fn kind(role: Option<&str>, inbox: bool) -> Kind {
    match role.filter(|name| !registry::manual(name)) {
        Some(name) if registry::find(name).is_some_and(|e| e.class == Class::Sort) => Kind::Sorting,
        Some(_) => Kind::Automated,
        None if inbox => Kind::Automated,
        None => Kind::Manual,
    }
}

/// Whether work started from inside job `id` is automated: unless that job is
/// bound as manual (or is unknown or unreadable, which fails closed).
pub fn automated_parent(cfg: &Config, id: &str) -> bool {
    let job = Job::new(cfg, id);
    !job.dir.is_dir() || admission(&job).map_or(true, |a| !matches!(a.kind, Kind::Manual))
}

pub fn identify(
    cfg: &Config,
    project: &str,
    automatic: bool,
    local: bool,
) -> Result<Identity, String> {
    let repo = crate::pick::github_repo(cfg, project);
    if !repo.is_empty() {
        return Ok(Identity::Repository(repo));
    }
    if local || !automatic {
        Ok(Identity::Local)
    } else {
        Err("repository identity is unresolved; local automation requires --local-work".into())
    }
}

fn read_admission(job: &Job) -> Result<Option<Admission>, String> {
    match fs::read(path(job, "admission")) {
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn admission(job: &Job) -> Result<Admission, String> {
    if let Some(record) = read_admission(job)? {
        return Ok(record);
    }
    let source = read(&crate::ask::host_path(job, "source"))
        .and_then(|s| s.split_once('#').map(|(repo, _)| repo.to_owned()));
    let identity = match source {
        Some(repo) => Identity::Repository(repo),
        None => identify(
            job.cfg,
            &crate::job::Request::load(job)?.project,
            true,
            false,
        )?,
    };
    // Legacy automation is never inferred to be local from a failed
    // lookup. Modern launchers bind identity before exposing job state.
    bind(job, identity, Kind::Automated)?;
    read_admission(job)?
        .ok_or_else(|| "policy admission record disappeared after binding".to_owned())
}
pub fn denied(job: &Job) -> bool {
    denial(job).is_some()
}

/// What in the settings denies the job now, if anything: [`denial_by`] at
/// the level they read.
pub(crate) fn denial(job: &Job) -> Option<Rule> {
    let settings = job.cfg.settings.as_ref();
    denial_by(job, level(settings), |repo| {
        settings.map_or(Err(String::new()), |s| s.decision(repo))
    })
}

/// The pipeline's level these settings read: `off` with none, or when it
/// can't be read.
pub(crate) fn level(settings: Option<&burrow_settings::Config>) -> Level {
    settings.map_or(Level::Off, burrow_settings::Config::level)
}

/// [`denied`] at the pipeline's `level`, by the decision `decide` gives for
/// a repository, so a scan can ask the settings once per repository and
/// judge every job by the same one. Below its layer (`jobs`, unless its
/// starter said) every job but a manual one is denied, local and sorting
/// ones too (docs/CANON.md, The pipeline switch): the level comes before
/// any repository's say.
pub fn denied_by(
    job: &Job,
    level: Level,
    decide: impl FnMut(&str) -> Result<burrow_settings::Decision, String>,
) -> bool {
    denial_by(job, level, decide).is_some()
}

fn judge_policy(
    identity: &Identity,
    kind: &Kind,
    layer: Layer,
    level: Level,
    mut decide: impl FnMut(&str) -> Result<burrow_settings::Decision, String>,
) -> Option<Rule> {
    if !matches!(kind, Kind::Manual) && !layer.runs_at(level) {
        return Some(Rule::Level);
    }
    let Identity::Repository(repo) = identity else {
        return None;
    };
    let Ok(d) = decide(repo) else {
        return Some(Rule::Unreadable);
    };
    if d.vacate {
        Some(Rule::Paused)
    } else if matches!(kind, Kind::Automated) && !d.admits(layer) {
        Some(if layer.runs_at(d.level) {
            Rule::Allowed
        } else {
            Rule::Level
        })
    } else {
        None
    }
}

/// [`denied_by`], saying by which rule: what a park on the policy waits on.
pub(crate) fn denial_by(
    job: &Job,
    level: Level,
    decide: impl FnMut(&str) -> Result<burrow_settings::Decision, String>,
) -> Option<Rule> {
    let Ok(a) = admission(job) else {
        return Some(Rule::Unreadable);
    };
    judge_policy(&a.identity, &a.kind, a.layer, level, decide)
}

/// Read-only [`denial_by`]: never writes `policy-admission` or spawns `git`.
/// None for a job with no admission bound yet, which the policy's pass binds
/// before it judges; unreadable or malformed admission records fail closed.
pub(crate) fn denial_read_by(
    job: &Job,
    level: Level,
    decide: impl FnMut(&str) -> Result<burrow_settings::Decision, String>,
) -> Option<Rule> {
    match read_admission(job) {
        Ok(Some(a)) => judge_policy(&a.identity, &a.kind, a.layer, level, decide),
        Ok(None) => None,
        Err(_) => Some(Rule::Unreadable),
    }
}

/// [`denial`] for a reader that only reads: none for a job with no
/// admission bound yet, which the policy's pass binds before it judges.
pub(crate) fn denial_read(job: &Job) -> Option<Rule> {
    let settings = job.cfg.settings.as_ref();
    denial_read_by(job, level(settings), |repo| {
        settings.map_or(Err(String::new()), |s| s.decision(repo))
    })
}

/// Whether a job with `(identity, kind, layer)` would be denied by the
/// settings now, before creating its directory or parking it.
pub(crate) fn would_deny(
    cfg: &Config,
    identity: &Identity,
    kind: &Kind,
    layer: Layer,
) -> Option<Rule> {
    let settings = cfg.settings.as_ref();
    judge_policy(identity, kind, layer, level(settings), |repo| {
        settings.map_or(Err(String::new()), |s| s.decision(repo))
    })
}

/// One read of the pipeline's settings, so a scan judges every job against
/// the same snapshot and level without reloading settings per job.
pub(crate) struct View {
    level: Level,
    policy: Option<Result<burrow_settings::Snapshot, String>>,
}

impl View {
    pub(crate) fn load(cfg: &Config) -> Self {
        let settings = cfg.settings.as_ref();
        let policy = settings.map(burrow_settings::Config::snapshot);
        let level = match &policy {
            Some(Ok(snapshot)) => snapshot.level(),
            _ => level(settings),
        };
        Self { level, policy }
    }

    fn decide(&self, repo: &str) -> Result<burrow_settings::Decision, String> {
        match &self.policy {
            Some(Ok(snapshot)) => Ok(snapshot.decision(repo)),
            Some(Err(e)) => Err(e.clone()),
            None => Err(String::new()),
        }
    }

    pub(crate) fn denial(&self, job: &Job) -> Option<Rule> {
        denial_by(job, self.level, |repo| self.decide(repo))
    }

    pub(crate) fn denied(&self, job: &Job) -> bool {
        self.denial(job).is_some()
    }

    pub(crate) fn denied_read(&self, job: &Job) -> bool {
        denial_read_by(job, self.level, |repo| self.decide(repo)).is_some()
    }
}

/// Bound identity for downstream runtime readers, never mutable job metadata.
pub(crate) fn repository(job: &Job) -> Option<String> {
    match admission(job).ok()?.identity {
        Identity::Repository(repo) => Some(repo),
        Identity::Local => None,
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Park {
    pub state: String,
    pub turn: String,
    pub first: bool,
    pub at: i64,
    /// What it waits for, in the words `proj status` says ([`Wait::says`]),
    /// which an older proj reads. None in a park from before it was kept.
    #[serde(default)]
    wait: Option<String>,
    /// What ends it. None in a park from before waits were typed, whose
    /// words say it ([`Wait::said`]): a park that names no wait is an orphan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ends: Option<Wait>,
}

impl Park {
    /// A park of `turn`, from `state`, since `at`, that `wait` ends.
    pub fn new(state: &str, turn: &str, first: bool, at: i64, wait: Wait) -> Park {
        let mut park = Park {
            state: state.into(),
            turn: turn.into(),
            first,
            at,
            wait: None,
            ends: None,
        };
        park.waiting(wait);
        park
    }

    /// What ends it.
    pub fn wait(&self) -> Wait {
        self.ends
            .clone()
            .unwrap_or_else(|| Wait::said(self.wait.as_deref()))
    }

    fn waiting(&mut self, wait: Wait) {
        self.wait = Some(wait.says());
        self.ends = Some(wait);
    }
}

pub fn parked(job: &Job) -> bool {
    path(job, "park").exists()
}

/// Whether policy may still run the job's last turn again: a restoration
/// released but not yet accepted by its `_exec` (`restoring`), which
/// reconciliation relaunches under the same turn number, or rolls back to the
/// parked turn, if it fails or dies first; or a park waiting for release.
/// `restoring` is read before `park`: the unlocked rename from one to the other
/// is then never missed, and the rename back runs under the job's lock.
pub(crate) fn pending(job: &Job) -> bool {
    path(job, "restoring").exists() || parked(job)
}

/// Since when a parked job waits, as its park says.
pub(crate) fn parked_at(job: &Job) -> Option<i64> {
    let bytes = fs::read(path(job, "park")).ok()?;
    Some(serde_json::from_slice::<Park>(&bytes).ok()?.at)
}

/// What a parked job waits on, as its park says: None for a job with no
/// park that can be read.
pub(crate) fn waits_for(job: &Job) -> Option<Wait> {
    let bytes = fs::read(path(job, "park")).ok()?;
    Some(serde_json::from_slice::<Park>(&bytes).ok()?.wait())
}

/// Park the job's latest turn until `wait` ends: one the policy's pass can
/// read ([`Wait::parks`]), or the park is refused. A park of the same turn
/// is left as it is: its wait changes only through [`refresh`], under the
/// job's lock.
pub fn mark(job: &Job, state: &str, mut first: bool, wait: Wait) -> Result<(), String> {
    if !wait.parks() {
        return Err(format!(
            "a park waits only on what the policy reads, not {}",
            wait.label()
        ));
    }
    let turn = job.turns().unwrap_or_default();
    if let Ok(bytes) = fs::read(path(job, "park")) {
        let prior: Park = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if prior.turn == turn {
            return Ok(());
        }
        first |= prior.first;
    }
    let retry = crate::retry::Checkpoint::load(job, &turn).ok().flatten();
    if let Some(checkpoint) = &retry {
        first |= checkpoint.first;
    }
    let record = Park::new(state, &turn, first, now(), wait);
    let mut order = None;
    if let Ok(entries) = fs::read_dir(job.cfg.jobs.join(".queue")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if crate::slot::job_of(&name) == job.id && !name.starts_with('.') {
                order = Some(name);
            }
        }
    }
    let order = order
        .or_else(|| read(&path(job, "order")))
        .or_else(|| read(&job.turn_file(&turn, TurnFile::QueueOrder)))
        .or_else(|| retry.map(|checkpoint| checkpoint.queue().0.to_owned()))
        .unwrap_or_else(|| {
            format!(
                "{}-{}-{}",
                if first { 1 } else { 2 },
                crate::mtime_nanos(&job.prompt(&turn)).unwrap_or_else(crate::now_nanos),
                job.id
            )
        });
    swap(&path(job, "order"), &order).map_err(|e| e.to_string())?;
    swap(
        &path(job, "park"),
        &serde_json::to_string(&record).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    // After the park: a pass that takes the job out of its index before
    // this then sees the park, and one after it sees the job put back.
    crate::live::track(job.cfg, job.id);
    wake(job.cfg);
    Ok(())
}

/// A parked job now waits on `wait`. Under the job's lock (`_held`), which
/// stops and turn starts take, so it reads the park as it stands: only a
/// park of the job's latest turn takes the reason, and nothing else in it
/// changes. One a stop removed, or a newer turn's start replaced, is left as
/// it is, and no park is ever made here.
fn refresh(job: &Job, _held: &crate::held::Held, wait: Wait) -> Result<(), String> {
    let bytes = match fs::read(path(job, "park")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let mut park: Park = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if job.turns().as_deref() != Some(park.turn.as_str()) || park.wait() == wait {
        return Ok(());
    }
    park.waiting(wait);
    swap(
        &path(job, "park"),
        &serde_json::to_string(&park).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

/// Runs in its own independent unit, so vacating the caller cannot kill the
/// reconciler. All records are committed before stopping any process group.
/// Always a pass: for a caller that may have freed capacity no wake says
/// (an inbox pass, as it ends).
pub fn reconcile(cfg: &Config) -> Result<(), String> {
    run(cfg, true)
}

/// `proj _policy`, which its units start on each wake, boot and switch
/// ([`crate::policy_wake`]): a pass, unless none was woken and nothing it
/// reads changed since the last that finished.
pub fn reconcile_woken(cfg: &Config) -> Result<(), String> {
    run(cfg, false)
}

fn run(cfg: &Config, mut woken: bool) -> Result<(), String> {
    fs::create_dir_all(&cfg.jobs).map_err(|e| e.to_string())?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cfg.jobs.join(".policy.lock"))
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    loop {
        // The wakes first, then what they say changed: one raised from here
        // on ends this pass with a changed generation, or starts the next.
        woken |= crate::policy_wake::take(cfg);
        let before = generation(cfg)?;
        if !woken && crate::policy_wake::idle(cfg, &read_policy(&before))? {
            // The scope's one-shot doesn't outlive the user's manager, whose
            // restart starts this with nothing changed: booked again if gone.
            return crate::policy_wake::arm_expiry(cfg);
        }
        // A pass that fails partway leaves the next one nothing to skip.
        crate::policy_wake::unsettle(cfg)?;
        let deferred = reconcile_pass(cfg, &before)?;
        if before == generation(cfg)? {
            if deferred {
                crate::policy_wake::retry(cfg)?;
            } else {
                crate::policy_wake::settled(cfg, &read_policy(&before))?;
            }
            return Ok(());
        }
        woken = true;
    }
}

fn overlay(cfg: &Config) -> Result<Vec<u8>, String> {
    let Some(settings) = &cfg.settings else {
        return Ok(Vec::new());
    };
    match fs::read(&settings.overlay) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

type Generation = (Vec<u8>, Level, Option<i64>, bool);

/// What a [`Generation`] says of the policy, its wake left out.
fn read_policy(generation: &Generation) -> (&[u8], &str, Option<i64>) {
    (&generation.0, generation.1.name(), generation.2)
}

fn generation(cfg: &Config) -> Result<Generation, String> {
    Ok((
        overlay(cfg)?,
        // A change of level parks or releases automated work like a
        // change of the overlay does.
        level(cfg.settings.as_ref()),
        // A malformed policy is still denied by each admission reader;
        // fingerprint its bytes without preventing vacating.
        cfg.settings
            .as_ref()
            .and_then(|s| s.scope_until().ok().flatten()),
        // A wake since the pass took them: something it read may have moved.
        crate::policy_wake::raised(cfg),
    ))
}

/// One pass over the live jobs ([`crate::live`]): whether it left work no
/// event will say it can finish.
fn reconcile_pass(cfg: &Config, release_generation: &Generation) -> Result<bool, String> {
    // One look at which job units are up, not one per job: a denied job
    // with nothing up and nothing held has nothing to vacate. Taken after
    // this pass's generation, so a unit started under an earlier policy is
    // either listed here or ends this pass with a changed generation; one
    // that starts after it finds itself denied and wakes the next
    // (`turn::exec`).
    let up =
        systemd::up(cfg, "proj-*.service").ok_or("could not list the job units that are up")?;
    let mut ids: Vec<_> = crate::live::candidates(cfg, &up)
        .map_err(|e| format!("could not list the live jobs: {e}"))?
        .into_iter()
        .collect();
    ids.sort_by_key(|id| read(&path(&Job::new(cfg, id), "order")).unwrap_or_else(|| id.clone()));
    // The policy, read once for the pass: every job judged by the same one.
    let policy = View::load(cfg);
    let mut errors = Vec::new();
    let mut deferred = false;
    for id in ids {
        let job = Job::new(cfg, &id);
        let was = parked(&job);
        match reconcile_job(cfg, &id, release_generation, &up, policy.denial(&job)) {
            Ok(left) => deferred |= left,
            Err(error) => errors.push(format!("{id}: {error}")),
        }
        if parked(&job) != was {
            crate::record::noted(&job, "the policy's pass");
        }
        crate::live::settle(cfg, &id, &up);
    }
    // What the watchdog watches, its waits as the policy leaves them: a job
    // it denied or parked drops out, and one it released rewatched itself.
    // Never every job there is, which would put back long-finished ones
    // whose waits were settled weeks ago.
    deferred |= !crate::waits::rewatch_all(cfg);
    crate::policy_wake::arm_expiry(cfg)?;
    use std::hash::{Hash, Hasher};
    let mut generation = std::collections::hash_map::DefaultHasher::new();
    if let Some(settings) = &cfg.settings {
        serde_json::to_string(settings)
            .map_err(|e| e.to_string())?
            .hash(&mut generation);
        match fs::read(&settings.overlay) {
            Ok(bytes) => bytes.hash(&mut generation),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.to_string()),
        }
        settings.scope_until()?.hash(&mut generation);
        settings.level().name().hash(&mut generation);
    }
    let generation = generation.finish().to_string();
    if read(&cfg.jobs.join(".policy-generation")).as_deref() != Some(&generation) {
        crate::job::kick(
            cfg,
            ["proj-watch".into(), "proj-inbox".into(), "autoland".into()],
        );
        swap(&cfg.jobs.join(".policy-generation"), &generation).map_err(|e| e.to_string())?;
    }
    if errors.is_empty() {
        Ok(deferred)
    } else {
        Err(errors.join("; "))
    }
}

/// One job's part of a pass, `denied` by the rule the pass judged it: whether
/// it left work no event will say it can finish.
#[expect(clippy::too_many_lines, reason = "legacy; split by job")]
fn reconcile_job(
    cfg: &Config,
    id: &str,
    release_generation: &Generation,
    up: &std::collections::HashSet<String>,
    denied: Option<Rule>,
) -> Result<bool, String> {
    let job = Job::new(cfg, id);
    if path(&job, "restoring").exists() && !parked(&job) && systemd::gone(cfg, &job.unit()) {
        let rec: Park =
            serde_json::from_slice(&fs::read(path(&job, "restoring")).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if job.turns().as_deref() != Some(&rec.turn) {
            // No _exec accepted this prepared restoration; retain its
            // prompt as an unstarted attempt, as ordinary launch does.
            job.set_turns(rec.turn.parse().map_err(|_| "invalid parked turn")?)
                .map_err(|e| e.to_string())?;
        }
        fs::rename(path(&job, "restoring"), path(&job, "park")).map_err(|e| e.to_string())?;
    }
    if job.turns().is_none() {
        return Ok(false);
    }
    let mut left = false;
    if let Some(rule) = denied {
        if !parked(&job) && !up.contains(&job.unit()) && job.holds()?.is_empty() {
            return Ok(false);
        }
        // Activating and deactivating units can still hold descendants and
        // inherited locks; only a known gone unit has vacated.
        let active = !systemd::gone(cfg, &job.unit());
        if !parked(&job) {
            if !active && job.holds()?.is_empty() {
                return Ok(false);
            }
            let state = job.state();
            let first = job.turns().is_some_and(|n| {
                read(&job.turn_file(&n, TurnFile::Priority)).as_deref() == Some("first")
            });
            mark(&job, &state, first, Wait::Policy(rule))?;
        } else if let Some(held) = job.try_lock().map_err(|e| e.to_string())? {
            refresh(&job, &held, Wait::Policy(rule))?;
        } else {
            // A stop or a turn start holding it is changing the park; a
            // later pass says what's left. Vacating never waits for either.
            left = waits_for(&job) != Some(Wait::Policy(rule));
        }
        // stop kills the complete cgroup: inherited job, heavy and engine
        // locks are freed even when descendants ignored TERM.
        if active {
            kill(cfg, &job.unit())?;
        }
        if let Ok(a) = admission(&job)
            && let Some(agent) = a.agent
        {
            agent_command(cfg, "stop", &agent)?;
        }
        remove_places(cfg, id)?;
    } else if parked(&job) {
        // Turning off is immediate; turning on must traverse one ordered
        // generation. Otherwise an unpause mid-pass can release a later
        // job after an earlier one was already skipped under the old pause.
        if &generation(cfg)? != release_generation {
            return Ok(false);
        }
        // Both can block; a policy change meanwhile ends this pass, and the
        // next one restarts from the front of the order.
        let held = job.lock().map_err(|e| e.to_string())?;
        if crate::budget::is_capped(&job) {
            cancel(&job)?;
            drop(held);
            return Ok(false);
        }
        if &generation(cfg)? != release_generation {
            return Ok(false);
        }
        // Its place first, from files and the units that are up: a parked
        // job with nowhere to run isn't released this pass, so GitHub isn't
        // asked about its issue either. Asking for every parked job on every
        // pass spent the installation's hourly allowance on jobs it couldn't
        // start (two thousand reads an hour with 127 parked).
        let capacity = crate::inbox::resumption::admission(cfg, &job)?;
        // What its park waits on, read as it stands: the pass judged the
        // settings, and its admission says the inbox's slots. Until that
        // ends it stays parked, whatever woke this pass; once it has,
        // what's still in the way (a slot) is what it waits on next.
        let wait = waits_for(&job).unwrap_or(Wait::Orphan);
        let mut facts = match &wait {
            Wait::Slot(_) | Wait::Policy(_) => Facts::of(cfg),
            other => Facts::local(cfg, &job, &[other]),
        };
        facts.settings = crate::wait::Settings::Allow;
        facts.admitted(&capacity);
        if !wait.ended(&facts) {
            return Ok(false);
        }
        // What frees its place wakes the policy: a turn's end, an unstick,
        // an inbox pass as it ends; and whichever look comes next reads it.
        if let crate::inbox::resumption::Resume::Waiting(slot) = capacity {
            return refresh(&job, &held, slot).map(|()| false);
        }
        match crate::inbox::enrollment::check(&job)? {
            crate::inbox::enrollment::Admission::Ready => (),
            crate::inbox::enrollment::Admission::Stopped(message) => {
                // A terminal worker has no release to retry. Also clear any
                // park left by a stop interrupted before policy cleanup.
                cancel(&job)?;
                eprintln!("{message}");
                return Ok(false);
            }
        }
        if &generation(cfg)? != release_generation {
            return Ok(false);
        }
        let mut rec: Park =
            serde_json::from_slice(&fs::read(path(&job, "park")).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if !systemd::gone(cfg, &job.unit()) {
            // Its end wakes the policy (`proj _ended`); should it never
            // come, a later pass tries again.
            return Ok(true);
        }
        shift_waits(&job, &mut rec)?;
        swap(
            &path(&job, "park"),
            &serde_json::to_string(&rec).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        // A release starts a fresh stall clock but retains queue order.
        swap(&path(&job, "released"), &now().to_string()).map_err(|e| e.to_string())?;
        fs::rename(path(&job, "park"), path(&job, "restoring")).map_err(|e| e.to_string())?;
        if let Ok(a) = admission(&job)
            && let Some(agent) = a.agent
        {
            agent_command(cfg, "start", &agent)?;
        }
        let result = if rec.state == "queued" {
            if job.retry_pending(&rec.turn) {
                crate::turn::identity::Identity::restore(&job, &rec.turn)?;
            }
            crate::turn::launch(cfg, &job, rec.first)
                .then_some(())
                .ok_or_else(|| format!("could not restore queued {id}"))
        } else if rec.state == "running" {
            let note = "The owner paused this repository and stopped the whole turn. Its worktrees and history were kept. Resume where you left off; inspect completed work before repeating any command.";
            let prompt = if crate::filled(&job.file(JobFile::Session)) {
                note.to_owned()
            } else {
                format!(
                    "{}\n\n{note}",
                    read(&job.prompt(&rec.turn)).unwrap_or_default()
                )
            };
            crate::turn::start_admitted(cfg, id, &prompt, rec.first, &capacity)
        } else {
            Ok(())
        };
        if let Err(e) = result {
            let _ = fs::rename(path(&job, "restoring"), path(&job, "park"));
            return Err(e);
        }
        if !matches!(rec.state.as_str(), "running" | "queued") {
            let _ = fs::remove_file(path(&job, "restoring"));
        }
        drop(held);
        crate::waits::rewatch(cfg, &[id]);
        crate::job::kick(
            cfg,
            ["proj-watch".into(), "proj-inbox".into(), "autoland".into()],
        );
    }
    Ok(left)
}

fn remove_places(cfg: &Config, id: &str) -> Result<(), String> {
    if let Ok(entries) = fs::read_dir(cfg.jobs.join(".queue")) {
        for e in entries.flatten() {
            if crate::slot::job_of(&e.file_name().to_string_lossy()) == id {
                match fs::remove_file(e.path()) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
    }
    let _ = fs::remove_file(cfg.jobs.join(".slots/.next"));
    Ok(())
}

pub(crate) fn kill(cfg: &Config, unit: &str) -> Result<(), String> {
    let _ = systemd::systemctl(cfg)
        .args(["kill", "--kill-whom=all", "--signal=SIGKILL", unit])
        .status();
    if systemd::stop(cfg, unit) != 0 && !systemd::gone(cfg, unit) {
        return Err(format!("could not vacate {unit}"));
    }
    Ok(())
}

/// Credit paused time with the question's current deadline authority. The
/// authority retains interval receipts, so retries and overlapping members
/// cannot credit the same time again, including across a move.
pub(crate) fn shift_waits(job: &Job, rec: &mut Park) -> Result<(), String> {
    let at = now();
    let elapsed = at.saturating_sub(rec.at);
    crate::ask::restore(job, rec.at, at)?;
    if let Some(text) = crate::record::await_text(job) {
        let shifted: String = crate::job::awaits(&text)
            .into_iter()
            .map(|mut a| {
                if let Ok(at) = a.since.parse::<i64>() {
                    a.since = at.saturating_add(elapsed).to_string();
                }
                a.line()
            })
            .collect();
        crate::record::mark(job, crate::record::Marker::Await)
            .swap(&shifted)
            .map_err(|e| e.to_string())?;
    }
    rec.at = at;
    Ok(())
}

/// Restoration is admitted only once its place is visible to the scheduler.
pub(crate) fn accepted(job: &Job) -> Result<(), String> {
    match fs::remove_file(path(job, "restoring")) {
        Ok(()) => {
            wake(job.cfg);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// systemd accepting a unit does not mean its queue entry is published yet.
/// Reserve earlier restored places until their owning pool has registered them.
pub(crate) fn earlier_pending(job: &Job) -> bool {
    let Some(order) = read(&path(job, "order")) else {
        return false;
    };
    let Ok(choice) = crate::engine::choice(job.cfg, job) else {
        return true;
    };
    // A restoration was a park first, so it's in the live index
    // ([`crate::live`]); every folder only before that was ever seeded.
    let ids = crate::live::indexed(job.cfg)
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            fs::read_dir(&job.cfg.jobs)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        });
    ids.into_iter().any(|id| {
        if id == job.id || id.starts_with('.') {
            return false;
        }
        let other = Job::new(job.cfg, &id);
        path(&other, "restoring").exists()
            && read(&path(&other, "order")).is_some_and(|earlier| earlier < order)
            && !denied(&other)
            && crate::engine::choice(job.cfg, &other).is_ok_and(|c| c.engine == choice.engine)
    })
}

fn agent_command(cfg: &Config, verb: &str, id: &str) -> Result<(), String> {
    let tool = cfg
        .agent_tool
        .as_ref()
        .ok_or("agent control is not configured")?;
    if !std::process::Command::new(tool)
        .args([verb, id])
        .status()
        .is_ok_and(|s| s.success())
    {
        return Err(format!("could not {verb} agent {id}"));
    }
    Ok(())
}

/// An explicit stop supersedes a park; release must never resurrect it.
/// The caller holds the job's turn-start lock and has stopped its unit.
pub(crate) fn cancel(job: &Job) -> Result<(), String> {
    for name in ["park", "restoring", "order", "released"] {
        match fs::remove_file(path(job, name)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.to_string()),
        }
    }
    remove_places(job.cfg, job.id)
}

/// Job completions and newly parked turns wake control directly, even with
/// the inbox/event dispatcher stopped. The epoch retains wakes during a pass.
pub(crate) fn wake(cfg: &Config) {
    let Some(unit) = &cfg.policy_unit else {
        return;
    };
    if let Err(error) = crate::policy_wake::raise(cfg) {
        eprintln!("proj: could not retain policy wake: {error}");
    }
    let _ = systemd::systemctl(cfg)
        .args(["start", "--no-block", unit])
        .output();
}

/// A turn starting: one a policy has since denied, after the pass that
/// change woke had listed the units that were up, wakes the next pass,
/// which that one missed (burrow#1693). Whether it did.
pub(crate) fn wake_if_denied(job: &Job) -> bool {
    let denied = denied(job);
    if denied {
        wake(job.cfg);
    }
    denied
}

#[cfg(test)]
mod parent_tests {
    use super::*;

    fn bound(cfg: &Config, id: &str, kind: Option<Kind>) {
        let job = Job::new(cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        if let Some(kind) = kind {
            bind(&job, Identity::Local, kind).unwrap();
        }
    }

    #[test]
    fn only_a_manual_parent_starts_manual_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: Config = serde_json::from_value(crate::config::tests::example()).unwrap();
        cfg.jobs = dir.path().join("jobs");
        bound(&cfg, "manual", Some(Kind::Manual));
        bound(&cfg, "sorting", Some(Kind::Sorting));
        bound(&cfg, "auto", Some(Kind::Automated));
        assert!(!automated_parent(&cfg, "manual"));
        assert!(automated_parent(&cfg, "sorting"));
        assert!(automated_parent(&cfg, "auto"));
        // Unknown parents fail closed.
        assert!(automated_parent(&cfg, "gone"));
    }
}

#[cfg(test)]
mod kind_tests {
    use super::*;

    #[test]
    fn kind_reads_registry_sort_class_without_hardcoding_role_names() {
        for e in registry::REGISTRY {
            let (alone, inbox) = match e.class {
                Class::Sort => (Kind::Sorting, Kind::Sorting),
                // Named manual is unnamed: its starter decides.
                Class::Manual => (Kind::Manual, Kind::Automated),
                _ => (Kind::Automated, Kind::Automated),
            };
            assert_eq!(kind(Some(e.name), false), alone, "{}", e.name);
            assert_eq!(kind(Some(e.name), true), inbox, "{}", e.name);
        }
        assert_eq!(kind(Some("unregistered-role"), false), Kind::Automated);
        assert_eq!(kind(None, true), Kind::Automated);
        assert_eq!(kind(None, false), Kind::Manual);

        let src = fs::read_to_string(burrow_test::manifest_dir!().join("src/policy.rs")).unwrap();
        let non_test = src.split("#[cfg(test)]").next().unwrap();
        for sort_role in registry::REGISTRY
            .iter()
            .filter(|e| matches!(e.class, Class::Sort | Class::Manual))
            .map(|e| e.name)
        {
            assert!(
                !non_test.contains(&format!("\"{sort_role}\"")),
                "policy.rs must read Class::Sort from registry rather than hardcoding {sort_role:?}"
            );
        }
    }
}
