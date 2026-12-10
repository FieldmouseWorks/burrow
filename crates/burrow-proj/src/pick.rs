//! Which waiting turns take a slot now, and which slots ([`pick`]); and what
//! class each job's turns go as ([`class`]), which that turns on.
//!
//! The last pipelineSlots of the maxJobs slots are for pipeline turns only
//! (work on the pipeline itself, in its own repos' projects: [`class`] says),
//! so one waits only on other pipeline turns, never on everyone else's long
//! jobs; a pipeline turn takes the lowest free slot, which keeps those for the
//! next one. A lead turn (pipeline work in a lead repo's project, what the
//! pipeline is built from) is a pipeline turn that goes first of all: ahead
//! of the whole line, the other pipeline turns included, except that it
//! leaves them the pipeline's own slots while one waits, so a lead repo's
//! backlog can't stop the work on what deploys it. Any other turn waits
//! while its project holds maxJobsPerProject slots (pipeline turns not
//! counted), and lets those behind it by meanwhile, so one project's jobs
//! never fill the machine. The last of a project's maxJobsPerProject stays free
//! for its steward turns (run --pipeline, outside the pipeline's own repos), so
//! its own lanes can't hold up its gates and conflict fixes: only a steward turn
//! starts when the project's other turns hold maxJobsPerProject - 1, or the one
//! slot when maxJobsPerProject is 1, so that slot still goes to whoever's in
//! line. Those other turns are every normal and first one, one that has waited
//! into first and one run --first alike, and a steward turn may use the whole
//! share.
//!
//! Everyone else's turns hold a slot whenever they have one that may start:
//! until they do, a pipeline turn, lead or not, leaves them one free ordinary
//! slot and takes what's left, so a backlog of pipeline work slows the others
//! and never stops them.

use std::collections::HashMap;
use std::fs;
use std::process::{Command, Stdio};

use crate::config::Config;
use crate::job::{Job, Request, Schedule};

/// What a turn goes as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Pipeline work in one of the lead repos' projects: first of all.
    Lead,
    /// Pipeline work in one of the pipeline's own projects.
    Pipeline,
    /// Pipeline work anywhere else, what the steward runs in a project: ahead
    /// of the line, with the first ones, within its project's cap, and it has
    /// the slot of that cap the others leave it.
    Steward,
    /// Ahead of the line: someone's waiting on it.
    First,
    Normal,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Lead => "lead",
            Class::Pipeline => "pipeline",
            Class::Steward => "steward",
            Class::First => "first",
            Class::Normal => "normal",
        }
    }

    pub fn parse(s: &str) -> Option<Class> {
        [
            Class::Lead,
            Class::Pipeline,
            Class::Steward,
            Class::First,
            Class::Normal,
        ]
        .into_iter()
        .find(|c| c.name() == s)
    }

    /// The pipeline's own: its slots are theirs, and no project cap holds them.
    pub fn pipeline(self) -> bool {
        matches!(self, Class::Lead | Class::Pipeline)
    }
}

/// What one project's turns hold, pipeline turns not counted, and how much of
/// it is its turns other than steward ones.
#[derive(Clone, Copy, Default)]
struct Share {
    held: usize,
    others: usize,
}

impl Share {
    /// Whether a turn of this class may start in this project: the last of
    /// its share stays free for steward turns, unless that's the whole share.
    fn admits(self, class: Class, per_project: usize) -> bool {
        self.held < per_project
            && (class == Class::Steward || self.others < per_project.saturating_sub(1).max(1))
    }

    fn add(&mut self, class: Option<Class>) {
        self.held += 1;
        if class != Some(Class::Steward) {
            self.others += 1;
        }
    }
}

/// A slot as a waiting turn sees it.
#[derive(Clone, Debug, PartialEq)]
pub enum Slot {
    Free,
    /// Taken, by a turn of this class (None when it can't be told) and project.
    Held {
        class: Option<Class>,
        project: String,
    },
}

/// A turn waiting in line, by the name of its place in it.
#[derive(Clone, Debug, PartialEq)]
pub struct Waiter {
    pub name: String,
    pub class: Class,
    pub project: String,
}

/// Every turn in line that may start now, by its index in `line`, with the
/// slot it takes (numbered from 1), in the order they're chosen. It hands out
/// every free slot it can in one look: a turn that finds itself here starts,
/// so free slots never wait on one named waiter's look. A pipeline turn
/// takes the lowest free slot unless a turn chosen after it needs that one
/// and only the pipeline's are left for it.
pub fn pick(cfg: &Config, slots: &[Slot], line: &[Waiter]) -> Vec<(usize, usize)> {
    pick_budget(cfg, slots, line, usize::MAX)
}

/// Allocate reserved shares within the available admission budget.
#[expect(clippy::too_many_lines, reason = "legacy; split by job")]
pub fn pick_budget(
    cfg: &Config,
    slots: &[Slot],
    line: &[Waiter],
    budget: usize,
) -> Vec<(usize, usize)> {
    let general = cfg.max_jobs.saturating_sub(cfg.pipeline_slots);
    let mut held: HashMap<&str, Share> = HashMap::new();
    let (mut theirs, mut ours) = (Vec::new(), Vec::new());
    for (i, slot) in slots.iter().enumerate() {
        match slot {
            Slot::Free if i < general => theirs.push(i + 1),
            Slot::Free => ours.push(i + 1),
            Slot::Held { class, project } => {
                if !class.is_some_and(Class::pipeline) {
                    held.entry(project).or_default().add(*class);
                }
            }
        }
    }
    // A slot's owed to everyone else's turns while none of theirs holds one
    // and one of them may start: its project's cap can't be holding it back
    // when none of theirs runs, unless the cap is none.
    let owed = usize::from(
        !theirs.is_empty()
            && held.is_empty()
            && cfg.max_jobs_per_project > 0
            && line.iter().any(|w| !w.class.pipeline()),
    );
    // Reservations consume only usable admission capacity. A non-lead
    // pipeline holder satisfies its share regardless of the physical slot it
    // took; lead holders do not. Ordinary work needs a free general slot.
    let spare = theirs.len().saturating_sub(owed);
    let pipeline_held = slots
        .iter()
        .filter(|s| {
            matches!(
                s,
                Slot::Held {
                    class: Some(Class::Pipeline),
                    ..
                }
            )
        })
        .count();
    let waiting_pipeline = line.iter().filter(|w| w.class == Class::Pipeline).count();
    let pipeline = waiting_pipeline
        .min(cfg.pipeline_slots.saturating_sub(pipeline_held))
        .min((theirs.len() + ours.len()).saturating_sub(owed));
    let capacity = (theirs.len() + ours.len()).min(budget);
    // Physical reservations remain the uncapped scheduler's contract. The
    // reset budget adds a separate reservation for unsatisfied shares only.
    let open = ours.len().saturating_sub(waiting_pipeline);
    let lead_capacity = if budget >= theirs.len() + ours.len() {
        spare + open
    } else {
        (spare + open).min(capacity.saturating_sub(owed + pipeline))
    };
    // Ordinary selections must leave room for the still-unsatisfied pipeline
    // share too: filename order need not match the census's current classes.
    // When the cap cannot fit both shares, retain the usable ordinary share.
    let pipeline_budget = pipeline.min(capacity.saturating_sub(owed));
    let (mut lead, mut others, mut pipelines) = (0, 0, 0);
    let mut went = Vec::new();
    let order = line
        .iter()
        .enumerate()
        .filter(|(_, w)| w.class == Class::Lead)
        .chain(
            line.iter()
                .enumerate()
                .filter(|(_, w)| w.class != Class::Lead),
        );
    for (i, w) in order {
        if went.len() >= capacity {
            break;
        }
        match w.class {
            Class::Lead => {
                if lead >= lead_capacity {
                    continue;
                }
                lead += 1;
            }
            Class::Pipeline => {
                if went.len() - others >= (spare + ours.len()).min(budget.saturating_sub(owed)) {
                    continue;
                }
            }
            Class::Steward | Class::First | Class::Normal => {
                if budget < theirs.len() + ours.len()
                    && went.len()
                        >= capacity.saturating_sub(pipeline_budget.saturating_sub(pipelines))
                {
                    continue;
                }
                let need = lead.saturating_sub(open);
                let h = held.entry(w.project.as_str()).or_default();
                if !h.admits(w.class, cfg.max_jobs_per_project) || others + need >= theirs.len() {
                    continue;
                }
                h.add(Some(w.class));
                others += 1;
            }
        }
        if w.class == Class::Pipeline {
            pipelines += 1;
        }
        went.push(i);
    }
    // Which slot each takes, lowest first: pipeline turns may have only what
    // the others chosen, and the slot owed to them, leave them of the slots
    // anyone may take.
    let mut loose = (theirs.len() - others).min(spare);
    let (mut theirs, mut ours) = (theirs.into_iter(), ours.into_iter());
    went.into_iter()
        .map(|i| {
            let n = if line[i].class.pipeline() && loose == 0 {
                ours.next()
            } else {
                if line[i].class.pipeline() {
                    loose -= 1;
                }
                theirs.next()
            };
            (i, n.expect("every turn chosen has a slot left"))
        })
        .collect()
}

/// A clone's origin URL, or nothing (no clone, no origin, or no path at all:
/// git -C "" would ask whatever repo it runs in).
pub fn origin(cfg: &Config, path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    Command::new(&cfg.tools.git)
        .args(["-C", path, "remote", "get-url", "origin"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim_end_matches('\n')
                .to_owned()
        })
        .unwrap_or_default()
}

/// The GitHub repo a clone is of, as owner/name in lower case: [`github_name`]
/// of its origin.
pub fn github_repo(cfg: &Config, path: &str) -> String {
    github_name(&origin(cfg, path)).unwrap_or_default()
}

/// The GitHub repo an origin is of, as owner/name in lower case, in any form
/// git takes (https, ssh:// or scp-like, a user or a .git or not), or None
/// for anything else: another host, a local path, a longer path, a query, or
/// a name GitHub wouldn't give (so what it gives is never more than a repo's
/// name, whatever else the origin holds).
pub fn github_name(url: &str) -> Option<String> {
    let url = url.to_lowercase();
    let url = url.strip_suffix('/').unwrap_or(&url);
    let url = url.strip_suffix(".git").unwrap_or(url);
    // An optional user, which holds neither @ nor /.
    let user = |s: &str| -> String {
        match s.split_once('@') {
            Some((u, rest)) if !u.is_empty() && !u.contains('/') => rest.to_owned(),
            _ => s.to_owned(),
        }
    };
    let rest = if let Some(r) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        user(r).strip_prefix("github.com/")?.to_owned()
    } else if let Some(r) = url.strip_prefix("ssh://") {
        let host = user(r);
        let r = host.strip_prefix("github.com")?;
        let r = match r.strip_prefix(':') {
            Some(p) => {
                let (port, path) = p.split_at(p.find('/')?);
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                path
            }
            None => r,
        };
        r.strip_prefix('/')?.to_owned()
    } else {
        user(url).strip_prefix("github.com:")?.to_owned()
    };
    let (owner, name) = rest.split_once('/')?;
    let ok = |s: &str, extra: &[u8]| {
        !s.is_empty()
            && s.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || extra.contains(&b)
            })
    };
    (ok(owner, b"") && ok(name, b"._")).then_some(rest)
}

/// Whether a repo ([`github_repo`]'s owner/name) is in a list of
/// OWNER/NAMEs, any case.
pub fn listed(repo: &str, list: &[String]) -> bool {
    !repo.is_empty() && list.iter().any(|r| r.to_lowercase() == repo)
}

/// Whether a path is the machine's flake, which deploys everything, wherever
/// its origin is. It's the same directory however either path spells it
/// (doubled or trailing slashes, dots, symlinks); a path that's empty or isn't
/// there is never it.
fn flake_project(cfg: &Config, path: &str) -> bool {
    matches!(
        (fs::canonicalize(path), fs::canonicalize(&cfg.flake)),
        (Ok(p), Ok(f)) if p == f
    )
}

/// Whether the project at a path is the pipeline's own: the flake, or a clone
/// of one of the pipeline's own repos.
pub fn pipeline_project(cfg: &Config, path: &str) -> bool {
    flake_project(cfg, path) || listed(&github_repo(cfg, path), &cfg.pipeline_repos)
}

/// The project a job runs in, from its host-protected request ([`Request`]);
/// "" when it can't be read.
pub fn project(job: &Job) -> String {
    Request::peek(job).map(|r| r.project).unwrap_or_default()
}

/// What's been found of each project's jobs' class: asking means git, so a
/// look at the line ([`crate::slot`]) makes one of these and asks once a project.
#[derive(Default)]
pub struct Classes(HashMap<String, Class>);

impl Classes {
    /// A job's class, from its host-protected schedule and request. One run
    /// with --pipeline is a pipeline one, every turn of it, only while its
    /// project is one of the pipeline's own; anywhere else it's steward, every
    /// turn of it, so it still goes ahead of the line, with the first ones, and
    /// has the slot of its project's cap the others leave it, but counts
    /// against that cap and stays off the pipeline's slots (one repo's PRs,
    /// waiting on that repo's own lock, can't fill the machine). In a lead
    /// repo's project it's lead. Asked anew by each new Classes, so a job whose
    /// repo was taken off a list since is held to it too. Otherwise first or
    /// normal, as the turn was started (`given`).
    pub fn class(&mut self, job: &Job, given: Class) -> Result<Class, String> {
        if !Schedule::peek(job)?.pipeline {
            return Ok(given);
        }
        let d = Request::peek(job)?.project;
        if let Some(&c) = self.0.get(&d) {
            return Ok(c);
        }
        let cfg = job.cfg;
        let r = github_repo(cfg, &d);
        let c = if listed(&r, &cfg.lead_repos) {
            Class::Lead
        } else if flake_project(cfg, &d) || listed(&r, &cfg.pipeline_repos) {
            Class::Pipeline
        } else {
            Class::Steward
        };
        self.0.insert(d, c);
        Ok(c)
    }

    /// A waiting turn's class now, and the name its place in line
    /// (PREFIX-WHEN-ID) should have for it: 0 lead or pipeline ([`pick`] takes
    /// lead ones first), 1 steward or first, 2 normal. Its prefix says what the turn
    /// itself is (2 normal, anything else first: run with --first, or waited
    /// past maxWait), and its class what that makes it now, so a job whose
    /// origin or list changed while it waits moves in line and is held to its
    /// project's cap as what it is now.
    pub fn place(&mut self, name: &str, job: &Job) -> Result<(Class, String), String> {
        let given = if name.starts_with("2-") {
            Class::Normal
        } else {
            Class::First
        };
        let c = self.class(job, given)?;
        let p = match c {
            Class::Lead | Class::Pipeline => 0,
            Class::Steward | Class::First => 1,
            Class::Normal => 2,
        };
        let mut chars = name.chars();
        chars.next();
        let rest = chars.as_str().strip_prefix('-').unwrap_or(name);
        Ok((c, format!("{p}-{rest}")))
    }
}

/// What proj says of a job that asked to be pipeline work and isn't, so a
/// mis-set origin or list doesn't quietly demote it: None for any other.
/// Never the origin itself, which can hold a token: only the repo it names.
pub fn demoted(job: &Job) -> Option<String> {
    if !Schedule::peek(job).is_ok_and(|s| s.pipeline) {
        return None;
    }
    let cfg = job.cfg;
    let d = project(job);
    if pipeline_project(cfg, &d) {
        return None;
    }
    let r = github_repo(cfg, &d);
    Some(if !r.is_empty() {
        format!(
            "asked as --pipeline, but its origin, github.com/{r}, isn't in pipelineRepos: it goes as a steward job"
        )
    } else if !origin(cfg, &d).is_empty() {
        "asked as --pipeline, but its origin isn't a GitHub repo's: it goes as a steward job"
            .to_owned()
    } else {
        "asked as --pipeline, but its project has no origin: it goes as a steward job".to_owned()
    })
}

#[cfg(test)]
mod tests;
