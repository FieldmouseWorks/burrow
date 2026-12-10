//! Transfer waiting turns across a deploy without starting another turn.
//!
//! The deployment's barrier owns the original census lock. Older schedulers
//! therefore cannot admit a retained retry while this event consumer moves
//! its existing turn to the current executable. Running turns and the
//! emergency pool retain their own locks and continue normally.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use serde::{Deserialize, Serialize};

mod authority;

use crate::held::Held;
use crate::record::{TurnFile, TurnMarker};
use crate::{config::Config, engine, job::Job, now_nanos, read, swap, systemd, turn};

/// How long a transfer that no file event can bring back waits for the next
/// look: a turn's launch is two seconds from its last, and what else holds
/// one up (see [`Later::at`]) is looked at again as often.
const RETRY: Duration = Duration::from_secs(2);

/// The most locks the watcher waits on at once, each on a thread of its
/// own: one a transfer held up by its job's lock, and the usage lock, so a
/// handful at most. Past it, what's held up is looked at again on [`RETRY`].
const WAITERS: usize = 32;

/// A lock a look found held, whose freeing brings the next look.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Busy {
    /// The lock of a job with a transfer to make.
    Job(String),
    /// The usage lock, under which a look first repairs usage admission.
    Usage,
}

/// What a look left for later, and so what brings the next one.
#[derive(Debug, Default)]
struct Later {
    /// Locks someone else held, whose freeing is what's waited for
    /// ([`wait_for_lock`]): a lock file's own close can't say it, as every
    /// look's probe closes it too.
    locked: Vec<Busy>,
    /// When to look again for a transfer held up by what no file event says:
    /// a launch two seconds from its last, a unit still ending, a failed
    /// prepare or launch, the census held, or an old parent not yet seen
    /// waiting.
    at: Option<Instant>,
}

impl Later {
    fn retry_in(&mut self, wait: Duration) {
        let at = Instant::now() + wait;
        self.at = Some(self.at.map_or(at, |was| was.min(at)));
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Checkpoint {
    pub waited: i64,
    pub said: Option<String>,
    pub deadline: Option<i64>,
    name: String,
    pub(crate) first: bool,
    /// An initial waiter differs from a turn which already ran, including an
    /// unlimited retry whose refusal format the reader cannot recognize.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained: Option<bool>,
}

impl Checkpoint {
    pub fn load(job: &Job, n: &str) -> io::Result<Option<Self>> {
        match crate::record::checkpoint(job, n) {
            Ok(bytes) => {
                let state: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                if !Self::valid_place(&state.name, job.id) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid retry queue place",
                    ));
                }
                Ok(Some(state))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn valid_place(name: &str, id: &str) -> bool {
        let parts: Vec<_> = name.splitn(3, '-').collect();
        parts.len() == 3
            && matches!(parts[0], "0" | "1" | "2")
            && !parts[1].is_empty()
            && parts[1].bytes().all(|b| b.is_ascii_digit())
            && parts[2] == id
            && !name.contains('/')
    }

    pub fn initial(&self) -> bool {
        !self
            .retained
            .unwrap_or(self.deadline.is_some() || self.said.is_some())
    }

    pub fn retry(job: &Job, n: &str, first: bool, waited: i64, said: &str) -> io::Result<()> {
        let state = Self {
            waited,
            said: Some(said.into()),
            first,
            retained: Some(true),
            deadline: crate::record::deadline(job, n),
            name: crate::slot::entry_at(
                job,
                job.id,
                if first {
                    crate::pick::Class::First
                } else {
                    crate::pick::Class::Normal
                },
                waited,
            ),
        };
        loop {
            let held = job.lock()?;
            if job.turns().as_deref() != Some(n)
                || crate::record::stopped(job, n)
                || crate::budget::is_capped(job)
            {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "retry was cancelled or superseded",
                ));
            }
            crate::turn::identity::Identity::capture(job, n).map_err(io::Error::other)?;
            match census(job) {
                Ok(_census) => {
                    crate::record::mark_turn(job, n, TurnMarker::RetryMigration)
                        .swap(&serde_json::to_string(&state)?)?;
                    crate::live::track(job.cfg, job.id);
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // Cancellation and emergency promotion remain available.
                    drop(held);
                    std::thread::sleep(Duration::from_secs(2));
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn resume(&self, job: &Job, n: &str, first: &Path) -> io::Result<PathBuf> {
        let _job = job.lock()?;
        if job.turns().as_deref() != Some(n)
            || crate::record::stopped(job, n)
            || crate::budget::is_capped(job)
            || !crate::record::transferring(job, n)
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "retry was cancelled or superseded",
            ));
        }
        // A missing or redirected prompt is not an empty conversation. Leave
        // the checkpoint pending until its actual prompt can be opened safely.
        let asked = String::from_utf8_lossy(&crate::state_reads::bytes(first)?).into_owned();
        if !self.initial()
            && let Some(dl) = self.deadline
        {
            crate::record::mark_turn(job, n, TurnMarker::Deadline)
                .write(format!("{}\n", dl + now_nanos() - self.waited))?;
        }
        let prompt = if let Some(said) = &self.said {
            let prompt = job.turn_file(n, TurnFile::Spent);
            crate::state_reads::write(
                &prompt,
                format!("{}\n\n{asked}", crate::usage::login::resumed(job.cfg, said)),
            )?;
            prompt
        } else {
            first.to_path_buf()
        };
        // Match an in-process retry: waiting consumed neither its turn
        // budget nor its next run's idle allowance. Keep the stream contents.
        if job.turn_file(n, TurnFile::Quiet).exists() {
            crate::state_reads::remove(job.turn_file(n, TurnFile::Quiet))?;
        }
        crate::state_reads::append(&job.turn_file(n, TurnFile::Jsonl))?
            .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::now()))?;
        crate::record::mark_turn(job, n, TurnMarker::RetryMigration).remove()?;
        let _ = crate::record::mark_turn(job, n, TurnMarker::RetryStartupFailed).remove();
        Ok(prompt)
    }

    pub fn queue(&self) -> (&str, i64) {
        (&self.name, self.waited)
    }
}

fn census(job: &Job) -> io::Result<Option<fs::File>> {
    if crate::record::unstuck_checked(job)
        .map_err(|e| io::Error::other(format!("couldn't read the job's schedule: {e}")))?
    {
        return Ok(None);
    }
    let file = fs::File::create(job.cfg.jobs.join(".slots/.admission-lock"))?;
    file.try_lock().map_err(io::Error::from)?;
    Ok(Some(file))
}

/// Pending ordinary turns remain in the census even with no live parent.
/// The caller owns the admission lock when publishing their saved places.
pub(crate) fn admission(cfg: &Config) -> io::Result<Vec<(String, String, i64)>> {
    admission_with(cfg, false, None)
}

/// Read-only [`admission`]: uses a caller-loaded policy snapshot and never
/// binds legacy `policy-admission` records or spawns `git`.
pub(crate) fn admission_read(
    cfg: &Config,
    policy: &crate::policy::View,
) -> io::Result<Vec<(String, String, i64)>> {
    admission_with(cfg, true, Some(policy))
}

fn admission_with(
    cfg: &Config,
    read_only: bool,
    policy: Option<&crate::policy::View>,
) -> io::Result<Vec<(String, String, i64)>> {
    let mut pending = Vec::new();
    let mut loaded_policy = None;
    let ids: Vec<String> = match crate::live::indexed(cfg).ok().flatten() {
        Some(ids) => ids,
        None => fs::read_dir(&cfg.jobs)?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|id| !id.starts_with('.'))
            .collect(),
    };
    for id in ids {
        let job = Job::new(cfg, &id);
        if !job.dir.is_dir() {
            continue;
        }
        let Some(n) = job.turns() else { continue };
        if !job.retry_pending(&n)
            || crate::policy::parked(&job)
            || crate::budget::is_capped(&job)
            || crate::record::unstuck(&job)
        {
            continue;
        }
        let view = match policy {
            Some(v) => v,
            None => loaded_policy.get_or_insert_with(|| crate::policy::View::load(cfg)),
        };
        let denied = if read_only {
            view.denied_read(&job)
        } else {
            view.denied(&job)
        };
        if denied {
            continue;
        }
        if let Some(state) = Checkpoint::load(&job, &n)? {
            pending.push((id, state.name, state.waited));
        }
    }
    Ok(pending)
}

/// Enumerate only this engine's turn parents, using argv and executable
/// identity rather than inherited environment or a possibly recycled pid.
fn parents(cfg: &Config) -> io::Result<Vec<(u32, String, bool)>> {
    let current = std::env::current_exe()?;
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")?.filter_map(Result::ok) {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(exe) = fs::read_link(entry.path().join("exe")) else {
            continue;
        };
        if exe == current {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<_> = bytes.split(|b| *b == 0).collect();
        if exe.file_name().and_then(|n| n.to_str()) != Some("burrow-proj")
            && !authority::legacy_handover(cfg, &exe, &args)
        {
            continue;
        }
        let Some(i) = args.iter().position(|a| *a == b"_exec") else {
            continue;
        };
        if let Some(id) = args.get(i + 1).and_then(|b| std::str::from_utf8(b).ok()) {
            // argv is not authority to address host paths outside this queue.
            if id.starts_with('.') || id.contains('/') {
                continue;
            }
            found.push((
                pid,
                id.to_owned(),
                args.get(i + 2).is_some_and(|s| *s == b"first"),
            ));
        }
    }
    Ok(found)
}

fn checkpoint(cfg: &Config, job: &Job, n: &str, pid: u32, first: bool) -> io::Result<Checkpoint> {
    let queue = cfg.jobs.join(".queue");
    let place = fs::read_dir(&queue)?.filter_map(Result::ok).find(|e| {
        Checkpoint::valid_place(&e.file_name().to_string_lossy(), job.id)
            && read(&e.path()).as_deref() == Some(pid.to_string().as_str())
    });
    let stream = job.turn_file(n, TurnFile::Jsonl);
    let said = engine::refused_file(&stream, 0).map(|(_, said)| said);
    // A legacy parent can be preempted after refusal but before it publishes
    // its place. Publication after reset must not turn that retained refusal
    // into fresh work that can bypass the draining cohort.
    let refusal = said.as_ref().and_then(|_| crate::mtime_nanos(&stream));
    let awaiting = crate::record::await_text(job)
        .filter(|s| s.starts_with("usage-limit\t"))
        .and_then(|_| crate::record::await_written(job));
    let waited = [
        place.as_ref().and_then(|e| crate::mtime_nanos(&e.path())),
        crate::mtime_nanos(&job.turn_file(n, TurnFile::Withdrawable)),
        refusal,
        awaiting,
    ]
    .into_iter()
    .flatten()
    .min()
    .unwrap_or_else(now_nanos);
    let name = place
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            crate::slot::entry_at(
                job,
                job.id,
                if first {
                    crate::pick::Class::First
                } else {
                    crate::pick::Class::Normal
                },
                waited,
            )
        });
    Ok(Checkpoint {
        waited,
        said,
        name,
        first,
        retained: Some(fs::metadata(&stream).is_ok_and(|m| m.len() > 0)),
        deadline: crate::record::deadline(job, n),
    })
}

/// The barrier is mandatory: observing a busy legacy census alone is not a
/// barrier; the system service owns it for the entire deployment, including
/// this consumer's restarts. A health check verifies its unit is active.
#[expect(clippy::too_many_lines, reason = "legacy; split by job")]
fn look(cfg: &Config) -> io::Result<Later> {
    // Repair the intermediate generation's serialized admission field before
    // replacing parents: still-running old writers must be able to record a
    // refusal while the rest of the transfer is in progress. A busy usage
    // lock defers this repair without blocking progress in independent pools.
    let release_error = crate::usage::admission_cutoff(cfg).err();
    let mut later = Later::default();
    for (pid, id, first) in parents(cfg)? {
        let job = Job::new(cfg, &id);
        if !job.dir.is_dir() || systemd::show(cfg, &job.unit(), "MainPID") != pid.to_string() {
            continue;
        }
        let Some(_lock) = job.try_lock()? else {
            later.locked.push(Busy::Job(id.clone()));
            continue;
        };
        let Some(n) = job.turns() else { continue };
        // Running turns keep their own locks and executable. Waiting
        // emergency turns must transfer too: an old initial handover can
        // itself be blocked on the fenced census. Their saved flag sends the
        // replacement straight back to its independent pool.
        if crate::record::has_slot(&job, &n)
            || crate::record::has_outcome(&job, &n)
            || crate::record::stopped(&job, &n)
        {
            continue;
        }
        // Confirm this is the unit's main process, not another user's argv.
        if systemd::show(cfg, &job.unit(), "MainPID") != pid.to_string() {
            continue;
        }
        if authority::holds_slot(cfg, pid)? {
            continue;
        }
        if Checkpoint::load(&job, &n)?.is_none() && !authority::legacy_waiting(cfg, pid)? {
            later.retry_in(RETRY);
            continue;
        }
        crate::ask::ensure(&job).map_err(io::Error::other)?;
        if Checkpoint::load(&job, &n)?.is_none() {
            let state = checkpoint(cfg, &job, &n, pid, first)?;
            authority::capture_legacy(&job, &n).map_err(io::Error::other)?;
            let _census = match census(&job) {
                Ok(held) => held,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    later.retry_in(RETRY);
                    continue;
                }
                Err(e) => return Err(e),
            };
            crate::record::mark_turn(&job, &n, TurnMarker::RetryMigration)
                .swap(&serde_json::to_string(&state)?)?;
            crate::live::track(cfg, &id);
        }
        // Validate the committed checkpoint before authorizing a stop.
        Checkpoint::load(&job, &n)?
            .ok_or_else(|| io::Error::other("missing transfer checkpoint"))?;
        // The checkpoint commits before stopping anything. The end hook and
        // watcher leave it alone; a crash or failed start is retried below.
        if systemd::stop(cfg, &job.unit()) != 0 {
            return Err(io::Error::other(format!(
                "couldn't stop {} for transfer",
                job.unit()
            )));
        }
    }
    for entry in fs::read_dir(&cfg.jobs)?.filter_map(Result::ok) {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        if id.starts_with('.') {
            continue;
        }
        let job = Job::new(cfg, &id);
        // A checkpoint of its latest turn (kept in the control root, not the
        // folder) is the one thing below that acts on a job, so a job with
        // none isn't locked: whoever holds its lock holds up nothing here, and
        // a folder being removed, whose own deletes wake this look, gets no
        // lock file put back into it. A checkpoint written after this read
        // wakes the watcher by its own rename (N.retry-migration). It is read
        // again under the lock, which says what any other error is.
        let Some(n) = job.turns() else { continue };
        if matches!(crate::record::checkpoint(&job, &n), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            continue;
        }
        let lock = match job.try_lock_existing() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => job.try_lock()?,
            held => held?,
        };
        let Some(_lock) = lock else {
            later.locked.push(Busy::Job(id.clone()));
            continue;
        };
        // One locked snapshot owns cancellation, turn identity and launch.
        let Some(n) = job.turns() else { continue };
        if crate::record::stopped(&job, &n) || job.retry_completed(&n) {
            match crate::record::mark_turn(&job, &n, TurnMarker::RetryMigration).remove() {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
            continue;
        }
        let Some(state) = Checkpoint::load(&job, &n)? else {
            continue;
        };
        crate::live::track(cfg, &id);
        if let Some(rule) = crate::policy::denial(&job) {
            crate::policy::mark(&job, "queued", state.first, crate::wait::Wait::Policy(rule))
                .map_err(io::Error::other)?;
            crate::record::noted(&job, "its transfer parked by the policy");
            continue;
        }
        // The ordered policy reconciler owns restoration of parked work.
        if crate::policy::parked(&job) || crate::policy::path(&job, "restoring").exists() {
            continue;
        }
        if systemd::active(cfg, &job.unit()) {
            continue;
        }
        let _capacity = match crate::inbox::resumption::admission(cfg, &job)
            .map_err(io::Error::other)?
        {
            crate::inbox::resumption::Resume::Ready(capacity) => capacity,
            crate::inbox::resumption::Resume::Waiting(wait) => {
                crate::policy::mark(&job, "queued", state.first, wait).map_err(io::Error::other)?;
                crate::record::noted(&job, "its transfer parked for capacity");
                continue;
            }
        };
        systemd::reset_failed(cfg, &job.unit());
        // A unit still ending is deferred, without holding up other pools.
        if systemd::show(cfg, &job.unit(), "LoadState") == "loaded" || job.end_pending() {
            later.retry_in(RETRY);
            continue;
        }
        let attempt = job.turn_file(&n, TurnFile::RetryAttempt);
        if let Some(at) = read(&attempt).and_then(|s| s.parse::<i64>().ok()) {
            let since = Duration::from_nanos(u64::try_from(now_nanos() - at).unwrap_or(0));
            if since < RETRY {
                later.retry_in(RETRY - since);
                continue;
            }
        }
        // Publish the rate limit before every launch, including startups that
        // cannot write an outcome. A crash cannot bypass the next delay.
        let prepare = || -> io::Result<()> {
            swap(&attempt, &now_nanos().to_string())?;
            crate::turn::identity::Identity::restore(&job, &n).map_err(io::Error::other)?;
            if crate::record::has_outcome(&job, &n) {
                crate::record::mark_turn(&job, &n, TurnMarker::Outcome).remove()?;
            }
            Ok(())
        };
        if let Err(error) = prepare() {
            eprintln!("proj: couldn't prepare retained retry {id}: {error}");
            later.retry_in(RETRY);
            continue;
        }
        if !turn::launch(cfg, &job, state.first) {
            later.retry_in(RETRY);
            continue;
        }
    }
    match release_error {
        // The usage lock busy: its repair waits for the look that comes
        // when that lock frees.
        Some(error) if error.kind() == io::ErrorKind::WouldBlock => later.locked.push(Busy::Usage),
        Some(error) => return Err(error),
        None => (),
    }
    Ok(later)
}

/// Watch both new job directories and each turn's slot removal. A look after
/// installing watches closes the creation race; overflow also causes a full
/// rescan. Between looks it waits for what the last one left (see [`Later`]):
/// a file event, a lock freeing, or the time a held-up transfer is due. With
/// nothing left and nothing changing, it doesn't look.
pub fn watch(cfg: &Config) -> io::Result<()> {
    watch_with(cfg, look)
}

fn watch_with(cfg: &Config, mut look: impl FnMut(&Config) -> io::Result<Later>) -> io::Result<()> {
    fs::create_dir_all(cfg.jobs.join(".queue"))?;
    fs::create_dir_all(cfg.jobs.join(".slots"))?;
    fs::create_dir_all(crate::ask::control_root(cfg))?;
    let fd = Arc::new(inotify::init(CreateFlags::CLOEXEC)?);
    // Every wake comes here: a relevant event, or a lock a look waited on
    // freeing. Kept until read, so none is lost to a look in progress.
    let (wake, woken) = mpsc::channel();
    let flags =
        WatchFlags::CREATE | WatchFlags::MOVED_TO | WatchFlags::DELETE | WatchFlags::CLOSE_WRITE;
    let mut watched = HashSet::new();
    // Each watch's folder, by its descriptor, for the events thread.
    let folders = Arc::new(Mutex::new(HashMap::new()));
    let mut roots = vec![];
    for root in [cfg.jobs.clone(), crate::ask::control_root(cfg)] {
        roots.push(inotify::add_watch(&*fd, &root, flags)?);
        watched.insert(root);
    }
    events(
        Arc::clone(&fd),
        cfg.jobs.clone(),
        roots,
        Arc::clone(&folders),
        wake.clone(),
    );
    let waiting = Arc::new(Mutex::new(HashSet::new()));
    loop {
        for path in fs::read_dir(&cfg.jobs)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .chain(
                fs::read_dir(crate::ask::control_root(cfg))?
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.is_dir()),
            )
        {
            if watched.insert(path.clone()) {
                let wd = inotify::add_watch(&*fd, &path, flags)?;
                folders
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(wd, path);
            }
        }
        // What woke this look, and whatever came since, is this look's to
        // see: taken before it looks, never after, so what comes while it
        // looks stays queued and ends the next wait at once.
        while let Ok(woke) = woken.try_recv() {
            woke?;
        }
        let mut later = look(cfg)?;
        for busy in later.locked.split_off(0) {
            if !wait_for_lock(cfg, busy, &waiting, &wake) {
                later.retry_in(RETRY);
            }
        }
        let woke = match later.at {
            None => woken.recv().map_err(io::Error::other)?,
            Some(at) => match woken.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(woke) => woke,
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(()),
                Err(e) => Err(io::Error::other(e)),
            },
        };
        woke?;
    }
}

/// Reads the watch's events on a thread of its own, waking the watcher for
/// each one a look could act on; an error ends the watcher. `roots` are the
/// watches on the jobs folder and the control root, where a job's own
/// folders are made; `folders`, every other watch's folder. One from a
/// folder that's no longer there wakes nothing: a job pruned
/// ([`crate::prune`]), its folder set aside, has nothing to transfer, and
/// what its removal deletes (its slot marks, and the watch's own end) would
/// otherwise wake a look for every job a prune takes.
fn events(
    fd: Arc<OwnedFd>,
    jobs: PathBuf,
    roots: Vec<i32>,
    folders: Arc<Mutex<HashMap<i32, PathBuf>>>,
    wake: mpsc::Sender<io::Result<()>>,
) {
    std::thread::spawn(move || {
        let mut buf = [MaybeUninit::uninit(); 16384];
        let mut events = inotify::Reader::new(&*fd, &mut buf);
        loop {
            let relevant = match events.next() {
                Ok(event)
                    if folders
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(&event.wd())
                        .is_some_and(|folder| !folder.is_dir()) =>
                {
                    false
                }
                Ok(event) => event.file_name().is_none_or(|name| {
                    let name = name.to_string_lossy();
                    name.ends_with(".slot")
                        || name.ends_with(".withdrawable")
                        || name.ends_with(".retry-migration")
                        || name.ends_with(".retry-wake")
                        || (name.starts_with(|c: char| c.is_ascii_digit()) && name.contains('-'))
                        // A job's folder, or its control folder, made: in a
                        // root, not a file named for a job elsewhere, as
                        // .waits-held/ID was, written for every job afresh
                        // by a proj from before the one watch file.
                        || (roots.contains(&event.wd()) && jobs.join(name.as_ref()).is_dir())
                }),
                Err(e) => {
                    let _ = wake.send(Err(e.into()));
                    return;
                }
            };
            if relevant && wake.send(Ok(())).is_err() {
                return;
            }
        }
    });
}

/// Waits on a thread of its own for a lock a look found held, and wakes the
/// watcher once it frees. False when it can't, for a timed look instead:
/// its lock file gone or not to be opened, or [`WAITERS`] waiting already.
/// One a lock, as one is enough.
///
/// The wait is exclusive, as a look's lock is: a shared one would end while
/// readers still held it, and the look find it busy again at once. It holds
/// the lock for no time at all, letting go as soon as it has it, so a turn
/// that wants it too waits for its holder, never for this. It opens the lock
/// file only if it's there, as a look does, and ends when that file's lock
/// is let go, the folder still there or not.
fn wait_for_lock(
    cfg: &Config,
    busy: Busy,
    waiting: &Arc<Mutex<HashSet<Busy>>>,
    wake: &mpsc::Sender<io::Result<()>>,
) -> bool {
    let mut locks = waiting.lock().unwrap_or_else(PoisonError::into_inner);
    if locks.contains(&busy) {
        return true;
    }
    if locks.len() >= WAITERS {
        return false;
    }
    let file = match &busy {
        Busy::Job(id) => Job::new(cfg, id).existing_lock_file(),
        Busy::Usage => fs::OpenOptions::new()
            .append(true)
            .open(cfg.jobs.join(".usage.lock")),
    };
    let Ok(file) = file else {
        return false;
    };
    locks.insert(busy.clone());
    let (waiting, wake) = (Arc::clone(waiting), wake.clone());
    std::thread::spawn(move || {
        if Held::lock(file).is_err() {
            // A wait that failed: the next look comes on the timer instead.
            std::thread::sleep(RETRY);
        }
        waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&busy);
        let _ = wake.send(Ok(()));
    });
    true
}

#[cfg(test)]
mod tests;
