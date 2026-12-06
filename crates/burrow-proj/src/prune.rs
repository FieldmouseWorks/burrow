//! A finished job's folders, pruned once it has been over for
//! `proj.pruneAfterDays` (burrow#1692): its folder in the jobs folder and
//! its control folder both go, and what's worth keeping stays as one line
//! of the kept record (`.pruned/pruned-YYYY-MM.jsonl`, by the month in its
//! id: named so the retry watcher's queue arm, which takes any name that
//! starts with a digit and holds a dash, doesn't wake on each line).
//! A pruned job reads as the ended job it was, by id and by key: `proj
//! lifecycle`, `state`, `find`, `why` and `log` answer from its line, and its
//! key's link stays. While its folder is there, the folder is what's read.
//!
//! A job is pruned only when it's ended and holds nothing open (its record's
//! [`crate::record::Record::at_work`]), its unit isn't up, the watchdog
//! doesn't hold it, no inbox record names it, and its own record says it
//! ended before the cutoff (`now - pruneAfterDays`, and never after the
//! start of an API credit's cycle, whose meter counts every turn in it).
//! Nothing that can't be dated by its id is ever pruned.
//!
//! The pass (`proj _prune`, run by proj-prune at each turn's end and the
//! events catch-up) tries each candidate's lock and leaves a busy one for
//! the next pass, so no turn waits for it. A job it kept back is looked at
//! again only once that could change (`kept-back.json`): when it would be
//! old enough, or in an hour for one still at work.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::held::Held;
use crate::job::Job;
use crate::record::JobFile;
use crate::{now, read};

/// The kept record's folder, in the jobs folder.
pub(crate) const DIR: &str = ".pruned";
/// Where a folder goes on its way out, in the jobs folder and the control
/// root: every walker of either skips a name with a dot.
const ASIDE: &str = ".pruning";
/// A folder that couldn't be removed, left in [`ASIDE`] for a person.
const STUCK: &str = ".stuck-";
/// Which jobs the last pass kept back, and when each is worth a look again.
const KEPT_BACK: &str = "kept-back.json";
/// Who the pass's own lines are by.
const PASS: &str = "proj _prune";
/// Who a correction's are by.
pub(crate) const CORRECTION: &str = "proj pruned";

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

/// What's kept of a pruned job: one line of the kept record. A later line
/// for the same id supersedes an earlier one ([`kept`]), so a correction is
/// a line of its own, saying who wrote it and when.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pruned {
    pub id: String,
    pub project: Option<String>,
    pub role: Option<String>,
    /// The issue or PR it worked on.
    pub link: Option<String>,
    /// Its latest turn.
    pub turn: Option<String>,
    /// How that turn ended: what `proj state` said of it.
    pub outcome: String,
    /// When it started, as its id says.
    pub started: Option<i64>,
    /// When it ended, as its own record said.
    pub ended: i64,
    /// When its folders went.
    pub pruned: i64,
    pub engine: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session: Option<String>,
    /// Who wrote this line: the pass, or a correction.
    pub by: String,
    /// When this line was written.
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Pruned {
    fn of(job: &Job, record: &crate::record::Record, ended: i64, now: i64) -> Self {
        let json = record.json(job.id);
        let turn = |k: &str| {
            json["turn"][k]
                .as_str()
                .map(str::to_owned)
                .or_else(|| json["turn"][k].as_u64().map(|n| n.to_string()))
        };
        Self {
            id: job.id.to_owned(),
            project: read(&job.file(JobFile::Project)),
            role: read(&job.file(JobFile::Role)),
            link: read(&job.file(JobFile::Link)),
            turn: turn("n").or_else(|| job.turns()),
            outcome: json["stage"].as_str().unwrap_or("failed").to_owned(),
            started: started(job.id).map(|(t, _)| t),
            ended,
            pruned: now,
            engine: turn("engine"),
            model: turn("model"),
            effort: turn("effort"),
            session: turn("session"),
            by: PASS.into(),
            at: now,
            note: None,
        }
    }

    /// What `proj log` and `proj why` say of it.
    pub fn says(&self) -> String {
        let mut out = format!(
            "{} ended {} on {} and was pruned on {}.",
            self.id,
            self.outcome,
            day(self.ended),
            day(self.pruned)
        );
        if let Some(link) = &self.link {
            out.push_str(&format!(" It worked on {link}."));
        }
        if let Some(note) = &self.note {
            out.push_str(&format!(" {note}"));
        }
        if self.by != PASS {
            out.push_str(&format!(" (Corrected by {} on {}.)", self.by, day(self.at)));
        }
        out.push('\n');
        out
    }

    /// `proj why --json`'s shape, as its readers read a record: the stage,
    /// no deadline, no ends, the latest turn, and the line itself.
    pub fn why_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "stage": self.outcome,
            "wait": [],
            "overdue_at": null,
            "ends": [],
            "turn": self.turn.as_ref().map(|n| serde_json::json!({
                "n": n.parse::<u64>().ok(), "engine": self.engine, "model": self.model,
                "effort": self.effort, "session": self.session,
            })),
            "pruned": self,
        })
    }
}

/// A day and time, in UTC.
fn day(at: i64) -> String {
    jiff::Timestamp::from_second(at)
        .map(|t| t.strftime("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|_| at.to_string())
}

/// When job `id` started, by its id (`NAME-YYYYMMDD-HHMMSS-TAG`, local
/// time), and its month (`YYYY-MM`), the kept record's file for it. None for
/// an id that doesn't say: such a job is never pruned.
pub(crate) fn started(id: &str) -> Option<(i64, String)> {
    let mut parts = id.rsplitn(4, '-');
    let tag = parts.next()?;
    let time = parts.next()?;
    let date = parts.next()?;
    parts.next().filter(|name| !name.is_empty())?;
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if tag.len() != 4 || !tag.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    if !digits(date, 8) || !digits(time, 6) {
        return None;
    }
    let at = jiff::tz::TimeZone::system()
        .to_timestamp(
            jiff::civil::DateTime::strptime("%Y%m%d-%H%M%S", format!("{date}-{time}")).ok()?,
        )
        .ok()?
        .as_second();
    Some((at, format!("{}-{}", &date[..4], &date[4..6])))
}

/// Cached kept-back deadlines keyed by job id along with the `pruneAfterDays`
/// retention window (`age`, in seconds) used to compute them, so lowering
/// retention immediately invalidates stale future deadlines.
#[derive(Debug, Default, Serialize, Deserialize)]
struct KeptBack {
    age: i64,
    jobs: BTreeMap<String, i64>,
}

/// Flushes directory entry updates (such as newly created subdirectories or JSONL files).
fn sync_dir(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

/// Creates `path` with owner-only (`0700`) permissions, tightening any existing
/// directory mode, and reports whether `path` did not yet exist.
fn ensure_private_dir(path: &Path) -> io::Result<bool> {
    let created = !path.exists();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(created)
}

/// The kept record: a file a month of JSON lines, and its lock, which the
/// pass and a correction take to write.
struct Store {
    dir: PathBuf,
}

impl Store {
    fn new(cfg: &Config) -> Self {
        Self {
            dir: cfg.jobs.join(DIR),
        }
    }

    fn lock(&self) -> io::Result<Held> {
        let created = ensure_private_dir(&self.dir)?;
        if created {
            sync_dir(&self.dir)?;
            if let Some(parent) = self.dir.parent() {
                sync_dir(parent)?;
            }
        }
        let f = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.dir.join(".lock"))?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        Held::lock(f)
    }

    /// Job `id`'s latest line, if it has one.
    fn latest(&self, id: &str) -> io::Result<Option<Pruned>> {
        let Some((_, month)) = started(id) else {
            return Ok(None);
        };
        let text = match fs::read_to_string(self.dir.join(format!("pruned-{month}.jsonl"))) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        // The latest line for it wins: read from the end.
        Ok(text
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<Pruned>(l).ok())
            .find(|p| p.id == id))
    }

    /// Adds `line`, under the store's lock (`_held`). Repairs any incomplete
    /// trailing line left by a prior failed write before appending, and rolls
    /// back a partial write on error so the record stays parseable.
    fn append(&self, line: &Pruned, _held: &Held) -> io::Result<()> {
        let (_, month) = started(&line.id)
            .ok_or_else(|| io::Error::other(format!("{}: no date in its id", line.id)))?;
        ensure_private_dir(&self.dir)?;
        let path = self.dir.join(format!("pruned-{month}.jsonl"));
        let created = !path.exists();
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        let len = f.metadata()?.len();
        let clean_len = if len == 0 {
            0
        } else {
            f.seek(SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            f.read_exact(&mut last)?;
            if last[0] == b'\n' {
                len
            } else {
                f.seek(SeekFrom::Start(0))?;
                let mut buf = Vec::new();
                f.read_to_end(&mut buf)?;
                let last_nl = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1) as u64;
                f.set_len(last_nl)?;
                f.sync_all()?;
                last_nl
            }
        };
        f.seek(SeekFrom::Start(clean_len))?;
        let entry = format!("{}\n", serde_json::to_string(line)?);
        if let Err(err) = f.write_all(entry.as_bytes()).and_then(|()| f.sync_all()) {
            let _ = f.set_len(clean_len);
            let _ = f.sync_all();
            return Err(err);
        }
        sync_dir(&self.dir)?;
        if (created || clean_len == 0)
            && let Some(parent) = self.dir.parent()
        {
            sync_dir(parent)?;
        }
        Ok(())
    }

    /// The ids a month's file has a pass's line for, read once a pass
    /// (`seen`) and kept up as the pass writes: a pass over a month's
    /// backlog reads its file once, not once a job.
    fn passed(&self, id: &str, seen: &mut BTreeMap<String, BTreeSet<String>>) -> io::Result<bool> {
        let Some((_, month)) = started(id) else {
            return Ok(false);
        };
        if !seen.contains_key(&month) {
            let ids = match fs::read_to_string(self.dir.join(format!("pruned-{month}.jsonl"))) {
                Ok(text) => text
                    .lines()
                    .filter_map(|l| serde_json::from_str::<Pruned>(l).ok())
                    .filter(|p| p.by == PASS)
                    .map(|p| p.id)
                    .collect(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
                Err(e) => return Err(e),
            };
            seen.insert(month.clone(), ids);
        }
        Ok(seen.get(&month).is_some_and(|ids| ids.contains(id)))
    }

    fn kept_back(&self, age: i64) -> BTreeMap<String, i64> {
        fs::read(self.dir.join(KEPT_BACK))
            .ok()
            .and_then(|b| serde_json::from_slice::<KeptBack>(&b).ok())
            .filter(|k| k.age == age)
            .map(|k| k.jobs)
            .unwrap_or_default()
    }

    fn keep_back(&self, age: i64, jobs: &BTreeMap<String, i64>) -> io::Result<()> {
        ensure_private_dir(&self.dir)?;
        let body = serde_json::to_string(&KeptBack {
            age,
            jobs: jobs.clone(),
        })?;
        crate::state_reads::write(self.dir.join(KEPT_BACK), body.as_bytes())
    }
}

/// Job `id`'s kept line, when it's been pruned: what reads it once its
/// folder is gone. Never asked while its folder is there, which wins.
pub fn kept(cfg: &Config, id: &str) -> Option<Pruned> {
    latest(cfg, id).ok().flatten()
}

/// [`kept`], or why the kept record can't be read: for what must tell a
/// job with no line from one whose line it couldn't see.
pub fn latest(cfg: &Config, id: &str) -> io::Result<Option<Pruned>> {
    Store::new(cfg).latest(id)
}

/// Whether job `id` has been pruned: its folder gone and its line there.
pub fn gone(cfg: &Config, id: &str) -> Option<Pruned> {
    if Job::new(cfg, id).dir.is_dir() {
        None
    } else {
        kept(cfg, id)
    }
}

/// Why the pass kept a job back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Why {
    /// Its unit is up.
    Up,
    /// The stall watchdog has it (its watch file names it).
    Watched,
    /// An inbox record names it.
    Inbox,
    /// It's parked, queued or running, or holds something open.
    AtWork,
    /// Its record couldn't be read.
    Unread,
    /// Nothing says when it ended.
    NoEnd,
    /// It ended too recently.
    Recent,
}

enum Verdict {
    Prune(Box<Pruned>),
    /// Kept, and not worth another look before then.
    Keep(Why, i64),
}

/// What a pass found and did.
#[derive(Debug, Default)]
pub struct Report {
    pub pruned: usize,
    /// Kept back this pass, by why.
    pub kept: BTreeMap<Why, usize>,
    /// Kept back by an earlier pass and not yet worth another look.
    pub not_due: usize,
    /// Its lock busy: left for the next pass.
    pub busy: usize,
    /// Jobs younger than the cutoff, or with no date in their id.
    pub young: usize,
    pub failed: Vec<String>,
}

impl Report {
    pub fn says(&self) -> String {
        let kept: Vec<String> = self
            .kept
            .iter()
            .map(|(w, n)| format!("{w:?} {n}"))
            .collect();
        format!(
            "pruned {}, kept {} ({}), not due {}, busy {}, young {}, failed {}\n",
            self.pruned,
            self.kept.values().sum::<usize>(),
            kept.join(", "),
            self.not_due,
            self.busy,
            self.young,
            self.failed.len()
        )
    }
}

/// What a pass looks at each candidate with, read once.
struct Look {
    cutoff: i64,
    age: i64,
    now: i64,
    up: std::collections::HashSet<String>,
    inbox: BTreeSet<String>,
    /// The jobs the stall watchdog has ([`crate::waits::watched`]); None
    /// when that couldn't be read.
    watched: Option<BTreeSet<String>>,
}

/// Settles any interrupted prunes from an earlier pass.
fn finish_aside(cfg: &Config, report: &mut Report) {
    let jobs_aside = cfg.jobs.join(ASIDE);
    match fs::read_dir(&jobs_aside) {
        Ok(entries) => {
            for e in entries {
                let e = match e {
                    Ok(e) => e,
                    Err(err) => {
                        report
                            .failed
                            .push(format!("{}: {err}", jobs_aside.display()));
                        continue;
                    }
                };
                let id = e.file_name().to_string_lossy().into_owned();
                if !id.starts_with(STUCK)
                    && let Err(e) = settle(cfg, &id)
                {
                    report.failed.push(format!("{id}: {e}"));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => report.failed.push(format!("{}: {e}", jobs_aside.display())),
    }
    finish(&crate::ask::control_root(cfg).join(ASIDE), report);
}

/// One pass: prunes what has aged out. `dry` only says what it would do:
/// it takes no lock and writes nothing of its own.
pub fn pass(cfg: &Config, dry: bool) -> Result<Report, String> {
    let now = now();
    let age = i64::from(cfg.prune_after_days) * DAY;
    let mut cutoff = now - age;
    if let Some(settings) = &cfg.settings
        && let Some(credit) = settings.credit()?
    {
        cutoff = cutoff.min(credit.cycle(now)?.start);
    }
    let store = Store::new(cfg);
    let mut report = Report::default();
    if !dry {
        finish_aside(cfg, &mut report);
    }
    let look = Look {
        cutoff,
        age,
        now,
        up: crate::systemd::up(cfg, "proj-*.service")
            .ok_or("could not list the job units that are up")?,
        inbox: inbox_jobs(cfg)?,
        watched: crate::waits::watched(cfg).ok(),
    };
    let was = store.kept_back(age);
    // The pass's lines, by month, read once a pass.
    let mut seen = BTreeMap::new();
    let mut kept_back = BTreeMap::new();
    let mut ids: Vec<String> = fs::read_dir(&cfg.jobs)
        .map_err(|e| format!("{}: {e}", cfg.jobs.display()))?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    ids.sort();
    for id in ids {
        if started(&id).is_none_or(|(at, _)| at > cutoff) {
            report.young += 1;
            continue;
        }
        if let Some(&due) = was.get(&id)
            && due > now
        {
            kept_back.insert(id, due);
            report.not_due += 1;
            continue;
        }
        let job = Job::new(cfg, &id);
        let held = if dry {
            None
        } else {
            let lock = match job.try_lock_existing() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => job.try_lock(),
                lock => lock,
            };
            match lock {
                Ok(Some(held)) => Some(held),
                Ok(None) => {
                    report.busy += 1;
                    continue;
                }
                Err(e) => {
                    report.failed.push(format!("{id}: {e}"));
                    continue;
                }
            }
        };
        match judge(&job, &look) {
            Verdict::Keep(why, due) => {
                *report.kept.entry(why).or_default() += 1;
                kept_back.insert(id, due);
            }
            Verdict::Prune(line) => match held {
                None => report.pruned += 1,
                Some(held) => match prune(cfg, &store, &mut seen, &job, &line, held) {
                    Ok(()) => report.pruned += 1,
                    Err(e) => report.failed.push(format!("{id}: {e}")),
                },
            },
        }
    }
    if !dry {
        store
            .keep_back(age, &kept_back)
            .map_err(|e| e.to_string())?;
    }
    Ok(report)
}

/// Whether `job` is pruned now, or kept back and till when. Only reads.
fn judge(job: &Job, look: &Look) -> Verdict {
    let soon = look.now + HOUR;
    if look.up.contains(&job.unit()) || look.up.contains(&job.end_unit()) {
        return Verdict::Keep(Why::Up, soon);
    }
    match &look.watched {
        Some(watched) if watched.contains(job.id) => return Verdict::Keep(Why::Watched, soon),
        Some(_) => (),
        None => return Verdict::Keep(Why::Unread, soon),
    }
    if look.inbox.contains(job.id) {
        return Verdict::Keep(Why::Inbox, soon);
    }
    if crate::budget::report::has_pending_reports(job) {
        return Verdict::Keep(Why::AtWork, soon);
    }
    let record = crate::record::derive(job);
    match record.at_work() {
        Err(_) => return Verdict::Keep(Why::Unread, look.now + DAY),
        Ok(true) => return Verdict::Keep(Why::AtWork, soon),
        Ok(false) => (),
    }
    let Some(ended) = crate::record::end_recorded(job) else {
        return Verdict::Keep(Why::NoEnd, look.now + DAY);
    };
    if ended > look.cutoff {
        return Verdict::Keep(Why::Recent, (ended + look.age).max(soon));
    }
    Verdict::Prune(Box::new(Pruned::of(job, &record, ended, look.now)))
}

/// Writes `line` (unless an earlier pass already did, and crashed before
/// the folder went), then sets the job's folder aside under its lock
/// (`held`), then its control folder, and removes both. Whoever waited on the
/// lock finds the folder gone ([`Job::lock`]). Its scratch, which a job that
/// ended without being over keeps for its next turn ([`crate::scratch::over`]),
/// is set aside too, its worktrees taken off their repos, for burrow-scratch
/// to remove: a pruned job has no next turn.
fn prune(
    cfg: &Config,
    store: &Store,
    seen: &mut BTreeMap<String, BTreeSet<String>>,
    job: &Job,
    line: &Pruned,
    held: Held,
) -> io::Result<()> {
    {
        let written = store.lock()?;
        if !store.passed(job.id, seen)? {
            store.append(line, &written)?;
            if let Some((_, month)) = started(job.id) {
                seen.entry(month).or_default().insert(job.id.to_owned());
            }
        }
    }
    let aside = cfg.jobs.join(ASIDE);
    ensure_private_dir(&aside)?;
    fs::rename(&job.dir, aside.join(job.id))?;
    drop(held);
    settle(cfg, job.id)
}

/// The rest of job `id`'s prune, once its folder is set aside: its scratch
/// set aside for burrow-scratch, its control folder set aside and removed,
/// and last its own folder, the marker that says there's more to do, so a
/// pass that stops partway leaves it for the next to finish.
fn settle(cfg: &Config, id: &str) -> io::Result<()> {
    crate::scratch::clear(cfg, id);
    let root = crate::ask::control_root(cfg);
    let control = root.join(id);
    let control_aside = root.join(ASIDE);
    if control.try_exists()? {
        ensure_private_dir(&control_aside)?;
        fs::rename(&control, control_aside.join(id))?;
    }
    let mut report = Report::default();
    let enumerated = finish(&control_aside, &mut report);
    if !enumerated || control_aside.join(id).try_exists().unwrap_or(true) {
        return Err(io::Error::other(
            report.failed.first().cloned().unwrap_or_else(|| {
                format!(
                    "{}: control aside still present",
                    control_aside.join(id).display()
                )
            }),
        ));
    }
    let marker = cfg.jobs.join(ASIDE).join(id);
    if let Err(err) = fs::remove_dir_all(&marker) {
        report.failed.push(format!("{}: {err}", marker.display()));
        let _ = fs::rename(&marker, cfg.jobs.join(ASIDE).join(format!("{STUCK}{id}")));
    }
    match report.failed.first() {
        None => Ok(()),
        Some(e) => Err(io::Error::other(e.clone())),
    }
}

/// What `folder` makes of job `id`'s folder, or, once it's pruned, what
/// `line` makes of its kept line. A read that overlaps a prune can find the
/// folder half gone; the line is written before the folder goes, so a look
/// after the read that finds the folder gone takes the line instead.
pub fn read_job<T>(
    cfg: &Config,
    id: &str,
    folder: impl FnOnce() -> T,
    line: impl FnOnce(Pruned) -> T,
) -> T {
    if let Some(pruned) = gone(cfg, id) {
        return line(pruned);
    }
    let got = folder();
    match gone(cfg, id) {
        Some(pruned) => line(pruned),
        None => got,
    }
}

/// Removes what's set aside in `aside`. One that can't be removed is left
/// there, renamed [`STUCK`], and not tried again. Returns whether `aside` was
/// enumerated without read errors (or did not exist).
fn finish(aside: &Path, report: &mut Report) -> bool {
    let entries = match fs::read_dir(aside) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
        Err(e) => {
            report.failed.push(format!("{}: {e}", aside.display()));
            return false;
        }
    };
    let mut enumerated = true;
    for e in entries {
        let e = match e {
            Ok(e) => e,
            Err(err) => {
                report.failed.push(format!("{}: {err}", aside.display()));
                enumerated = false;
                continue;
            }
        };
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(STUCK) {
            continue;
        }
        if let Err(err) = fs::remove_dir_all(e.path()) {
            report.failed.push(format!("{}: {err}", e.path().display()));
            let _ = fs::rename(e.path(), aside.join(format!("{STUCK}{name}")));
        }
    }
    enumerated
}

/// The jobs an inbox record names (a `job` file anywhere in its state). Any
/// of it that can't be read fails the pass, which prunes nothing then: what
/// it couldn't read may name a job. An inbox with no state yet names none.
fn inbox_jobs(cfg: &Config) -> Result<BTreeSet<String>, String> {
    let mut found = BTreeSet::new();
    let Some(inbox) = &cfg.inbox else {
        return Ok(found);
    };
    let fail = |p: &Path, e: io::Error| format!("the inbox's {}: {e}", p.display());
    let mut dirs = vec![inbox.state.clone()];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound && dir == inbox.state => continue,
            Err(e) => return Err(fail(&dir, e)),
        };
        for e in entries {
            let e = e.map_err(|err| fail(&dir, err))?;
            let kind = e.file_type().map_err(|err| fail(&e.path(), err))?;
            if kind.is_dir() {
                dirs.push(e.path());
            } else if e.file_name() == "job" {
                let id = fs::read_to_string(e.path()).map_err(|err| fail(&e.path(), err))?;
                let id = id.trim();
                if !id.is_empty() {
                    found.insert(id.to_owned());
                }
            }
        }
    }
    Ok(found)
}

/// `proj pruned ID [--outcome WORD] [--link URL] [--note TEXT]`: job ID's
/// kept line, or a correction of it, written as a line of its own under the
/// store's lock, by [`CORRECTION`], now.
pub fn command(cfg: &Config, args: &[String]) -> Result<String, String> {
    let usage = "usage: proj pruned ID [--outcome WORD] [--link URL] [--note TEXT]";
    let id = args.first().ok_or(usage)?;
    let store = Store::new(cfg);
    let mut changes = args[1..].chunks(2);
    if args.len() == 1 {
        return match store.latest(id).map_err(|e| e.to_string())? {
            Some(line) => Ok(format!(
                "{}\n",
                serde_json::to_string(&line).map_err(|e| e.to_string())?
            )),
            None => Err(format!("{id} has no kept line")),
        };
    }
    let written = store.lock().map_err(|e| e.to_string())?;
    let mut line = store
        .latest(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{id} has no kept line to correct"))?;
    for pair in changes.by_ref() {
        let [flag, value] = pair else {
            return Err(usage.into());
        };
        match flag.as_str() {
            "--outcome" => line.outcome = value.clone(),
            "--link" => line.link = Some(value.clone()),
            "--note" => line.note = Some(value.clone()),
            _ => return Err(usage.into()),
        }
    }
    line.by = CORRECTION.into();
    line.at = now();
    store.append(&line, &written).map_err(|e| e.to_string())?;
    Ok(format!(
        "{}\n",
        serde_json::to_string(&line).map_err(|e| e.to_string())?
    ))
}

#[cfg(test)]
mod tests;
