//! The facts a look reads for the waits it has in hand: the machine's own,
//! never GitHub's. The policy's pass reads only these; the watcher adds
//! what GitHub says of a PR or a plan step itself, as it reads it.

use super::{Facts, Kind, Settings, Wait};
use crate::config::Config;
use crate::inbox::resumption::Resume;
use crate::job::Job;
use crate::usage::login::Run;

impl Facts {
    /// The clock and the limits a wait's overdue time counts by.
    pub(crate) fn of(cfg: &Config) -> Facts {
        Facts {
            now: crate::now(),
            stall: cfg.stall_queued(),
            await_for: cfg.await_hours as i64 * 3600,
            ..Facts::default()
        }
    }

    /// What ends each of `waits` of `job`, as the machine says now. A slot
    /// of the inbox's is read by asking its admission, which lets go of
    /// what it took before this returns.
    pub(crate) fn local(cfg: &Config, job: &Job, waits: &[&Wait]) -> Facts {
        let mut f = Facts::of(cfg);
        // What proj-watch found on this turn's await, whichever of its
        // targets it was (a job over, a plan step landed, a PR changed, a
        // quota's or a usage hold's reset), when the next turn couldn't
        // start with it: nothing for a job that awaits nothing, or once
        // another turn has started.
        f.news = if crate::budget::is_capped_record(job) {
            None
        } else {
            crate::record::await_news(job)
        };
        let run = |engine: &str| Run::new(engine, crate::usage::login::sandboxed(cfg, job.id));
        for wait in waits {
            match wait {
                Wait::Slot(Kind::Inbox | Kind::Drain | Kind::Sorting) => {
                    if let Ok(resume) = crate::inbox::resumption::admission(cfg, job) {
                        f.admitted(&resume);
                    }
                }
                Wait::Job(id) => {
                    let other = Job::new(cfg, id);
                    if other.dir.is_dir() {
                        let record = crate::record::derive(&other);
                        if record.at_work() == Ok(false) {
                            f.closed.insert(id.clone());
                        }
                        if let Some(t) = record.overdue_at {
                            f.overdue.insert(id.clone(), t);
                        }
                    }
                }
                Wait::Usage(engine, _) => {
                    let hold = crate::usage::out_for(cfg, &run(engine));
                    f.meters
                        .insert(engine.clone(), hold.map_or(0, |s| s.release()));
                }
                Wait::Quota(_) => f.quota = crate::github_quota::held(cfg, job),
                Wait::Answer(q) => {
                    if crate::question::retiring(job, &q.id) {
                        f.answered.insert(q.id.clone());
                    }
                    if let Ok(Some(asked)) = crate::ask::load(job)
                        && asked.id.as_deref().unwrap_or_default() == q.id
                    {
                        f.deadlines.insert(q.id.clone(), asked.due);
                    }
                }
                Wait::Policy(_) => {
                    f.settings = match crate::policy::denial(job) {
                        Some(rule) => Settings::Deny(rule),
                        None => Settings::Allow,
                    }
                }
                Wait::Login(engine) => {
                    if !crate::usage::out_for(cfg, &run(engine)).is_some_and(|s| s.is_login()) {
                        f.logged_in.insert(engine.clone());
                    }
                }
                // A PR's change and a plan step's landing are GitHub's to
                // say: the watcher reads them, and notes what it found when
                // the turn it would start can't (the news above). The line's
                // own slots are its waiters', and an orphan has nothing to
                // read.
                Wait::Changed(..) | Wait::Plan(_) | Wait::Slot(_) | Wait::Orphan => (),
            }
        }
        f
    }

    /// What the inbox's admission said of the job: room in each of its
    /// slots, but the one it waits for.
    pub(crate) fn admitted(&mut self, resume: &Resume) {
        for kind in [Kind::Inbox, Kind::Drain, Kind::Sorting] {
            if !matches!(resume, Resume::Waiting(Wait::Slot(k)) if *k == kind) {
                self.free.insert(kind);
            }
        }
    }
}
