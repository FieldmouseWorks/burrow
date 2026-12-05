//! The jobs a policy pass may have to act on, so a pass costs what's live,
//! never every job folder there ever was (burrow#1693, I4).
//!
//! A pass acts only on a job that is parked or being restored, whose unit
//! is up, or that holds something open (a question, an await, a transfer):
//! anything else is settled, whatever the policy says. Its units come from
//! the one `list-units` a pass already takes; the rest from `jobs/.live/`,
//! an empty file per job, put there after each change that can make a job
//! one of them outside its unit ([`crate::policy::mark`] and the end of each
//! turn, `proj _ended`), and taken out by the pass once the job is settled
//! ([`settle`]). A writer adds its job after its change and the pass takes
//! one out before it looks, so a change that races the look is never lost:
//! either the look sees it, or the writer's add comes after the take.
//!
//! The first pass of each deployment and boot walks every folder once to
//! seed it: a proj from before the index (one a switch reverted to, or a
//! turn that outlived a switch) keeps none of it. A pass also puts back a
//! job it finds held open that the index missed. An index that may have
//! missed one is never trusted: a seed that couldn't read every folder or
//! write every entry isn't kept, and an entry a writer couldn't add drops
//! the seed, so the next pass walks every folder again.
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::Path;

use crate::config::Config;
use crate::job::Job;

const DIR: &str = ".live";
/// Beside the index, not in it, so an index that can't be written can
/// still be dropped ([`track`]).
const SEEDED: &str = ".live-seeded";

fn named(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('.') && !id.contains('/') && !id.ends_with(".new")
}

/// Put job `id` in the index: after the change that made it live. One it
/// can't be put in drops the seed, so the next pass walks every folder.
pub(crate) fn track(cfg: &Config, id: &str) {
    if let Err(e) = index(cfg, id) {
        eprintln!("proj: couldn't index live job {id}: {e}");
        match fs::remove_file(cfg.jobs.join(SEEDED)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                eprintln!("proj: couldn't drop the live jobs' index either: {e}");
            }
            _ => (),
        }
    }
}

fn index(cfg: &Config, id: &str) -> io::Result<()> {
    if !named(id) {
        return Ok(());
    }
    let dir = cfg.jobs.join(DIR);
    let mark = dir.join(id);
    if mark.exists() {
        return Ok(());
    }
    fs::create_dir_all(&dir)?;
    fs::write(&mark, "")
}

/// The job a unit `list-units` printed runs a turn of, if it's one's:
/// `proj-ID.service`, ID as [`crate::job::escape`] wrote it.
pub(crate) fn unit_job(unit: &str) -> Option<String> {
    let escaped = unit.strip_prefix("proj-")?.strip_suffix(".service")?;
    if escaped.contains('@') {
        return None;
    }
    let mut out = Vec::new();
    let bytes = escaped.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'-' => out.push(b'/'),
            b'\\' if bytes.get(i + 1) == Some(&b'x') => {
                let hex = escaped.get(i + 2..i + 4)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).ok().filter(|id| named(id))
}

/// Every name in `dir` (none when there's no `dir`), or why they couldn't
/// all be read: a partial list is never taken for the whole.
fn names(dir: &Path) -> io::Result<Vec<String>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// What the index was seeded for: this proj (its wrapper, which a switch
/// changes along with its config) and this boot.
fn seeded_for(cfg: &Config) -> String {
    let boot = crate::read(Path::new("/proc/sys/kernel/random/boot_id")).unwrap_or_default();
    format!("{}\n{boot}", cfg.me.display())
}

/// The indexed jobs, or None until the index is seeded for this proj and
/// boot.
pub(crate) fn indexed(cfg: &Config) -> io::Result<Option<Vec<String>>> {
    match fs::read_to_string(cfg.jobs.join(SEEDED)) {
        Ok(key) if key == seeded_for(cfg) => (),
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut ids: Vec<String> = names(&cfg.jobs.join(DIR))?
        .into_iter()
        .filter(|n| named(n))
        .collect();
    ids.sort();
    Ok(Some(ids))
}

/// Every job a pass looks at, given the job units `up`: the index (seeded
/// first if it isn't for this proj and boot), the jobs whose units are up, and those the
/// watchdog's waits and the queue name, which a proj from before the index
/// kept too. Every folder while the watch file isn't one, or was written
/// and isn't there: the pass that looks at them ends in a full rewatch,
/// which rebuilds it.
pub(crate) fn candidates(cfg: &Config, up: &HashSet<String>) -> io::Result<BTreeSet<String>> {
    if indexed(cfg)?.is_none() {
        seed(cfg, up)?;
    }
    let mut ids: BTreeSet<String> = indexed(cfg)?
        .ok_or_else(|| io::Error::other("the live jobs' index wasn't kept as seeded"))?
        .into_iter()
        .collect();
    ids.extend(up.iter().filter_map(|u| unit_job(u)));
    ids.extend(
        crate::waits::to_look_at(cfg)?
            .into_iter()
            .filter(|n| named(n)),
    );
    ids.extend(
        names(&cfg.jobs.join(".queue"))?
            .into_iter()
            .filter(|n| !n.starts_with('.'))
            .map(|n| crate::slot::job_of(&n).to_owned())
            .filter(|id| named(id)),
    );
    Ok(ids)
}

/// Walk every folder once, indexing each job that's live. Kept as seeded
/// only once every folder was read and every entry written: otherwise the
/// pass fails, and the next walks them all again.
fn seed(cfg: &Config, up: &HashSet<String>) -> io::Result<()> {
    let key = seeded_for(cfg);
    fs::create_dir_all(cfg.jobs.join(DIR))?;
    for id in names(&cfg.jobs)?.into_iter().filter(|n| named(n)) {
        let job = Job::new(cfg, &id);
        if job.dir.is_dir() && (up.contains(&job.unit()) || held(&job)) {
            index(cfg, &id)?;
        }
    }
    // A key lost or torn in a crash only seeds it again.
    fs::write(cfg.jobs.join(SEEDED), key)
}

/// Whether the job is parked or being restored, holds anything open (or
/// can't say it doesn't), or may have a wait for the watchdog: what keeps
/// it live with no unit up.
fn held(job: &Job) -> bool {
    crate::policy::pending(job)
        || crate::waits::may_wait(job)
        || job.holds().map_or(true, |h| !h.is_empty())
}

/// After a pass looked at job `id`: in the index while it's parked or holds
/// anything open (one a writer that keeps no index left there too), out of
/// it once it's settled, its folder gone, or nothing up, parked or held.
/// Taken out before the last look, so a writer's add after that look puts
/// it back.
pub(crate) fn settle(cfg: &Config, id: &str, up: &HashSet<String>) {
    let job = Job::new(cfg, id);
    let mark = cfg.jobs.join(DIR).join(id);
    if job.dir.is_dir() && held(&job) {
        track(cfg, id);
        return;
    }
    if !mark.exists() || (job.dir.is_dir() && up.contains(&job.unit())) {
        return;
    }
    match fs::remove_file(&mark) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            eprintln!("proj: couldn't unindex job {id}: {e}");
            return;
        }
    }
    // The list of units is the pass's, from before it looked: ask again.
    if job.dir.is_dir() && (held(&job) || !crate::systemd::gone(cfg, &job.unit())) {
        track(cfg, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::escape;

    fn rig() -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg: Config = serde_json::from_value(crate::config::tests::example()).unwrap();
        cfg.jobs = tmp.path().join("jobs");
        fs::create_dir_all(&cfg.jobs).unwrap();
        (tmp, cfg)
    }

    #[test]
    fn a_unit_names_its_job_back() {
        for id in ["box", "my box", "a-b", ".dot", "x%y", "ünï", "a:b_c.d"] {
            let unit = format!("proj-{}.service", escape(id));
            let back = unit_job(&unit);
            if id.starts_with('.') {
                assert_eq!(back, None, "{unit}");
            } else {
                assert_eq!(back.as_deref(), Some(id), "{unit}");
            }
        }
        assert_eq!(unit_job("proj-ended@box.service"), None);
        assert_eq!(unit_job("proj-box.timer"), None);
        assert_eq!(unit_job("other-box.service"), None);
        assert_eq!(unit_job("proj-bad\\xzz.service"), None);
    }

    #[test]
    fn candidates_are_the_index_units_waits_and_queue() {
        let (_tmp, mut cfg) = rig();
        for d in [".live", ".waits", ".waits-held", ".queue"] {
            fs::create_dir_all(cfg.jobs.join(d)).unwrap();
        }
        fs::write(cfg.jobs.join(SEEDED), seeded_for(&cfg)).unwrap();
        fs::write(cfg.jobs.join(".live/parked"), "").unwrap();
        // The watch file's, and what a proj from before kept per job.
        let file = cfg.jobs.join("../waits.json");
        cfg.waits = Some(file.clone());
        fs::write(
            &file,
            r#"{"at": 1, "items": {"watched": {}, "paused": {}}}"#,
        )
        .unwrap();
        fs::write(cfg.jobs.join(".waits/legacy"), "").unwrap();
        fs::write(cfg.jobs.join(".waits/half.new"), "").unwrap();
        fs::write(cfg.jobs.join(".waits-held/held"), "").unwrap();
        fs::write(cfg.jobs.join(".queue/2-17-queued one"), "").unwrap();
        fs::write(cfg.jobs.join(".queue/.next"), "").unwrap();
        let up: HashSet<String> = [
            format!("proj-{}.service", escape("run ning")),
            "proj-ended@x.service".to_owned(),
        ]
        .into();
        let got: Vec<_> = candidates(&cfg, &up).unwrap().into_iter().collect();
        assert_eq!(
            got,
            [
                "held",
                "legacy",
                "parked",
                "paused",
                "queued one",
                "run ning",
                "watched"
            ]
        );
    }

    #[test]
    fn a_watch_file_that_isnt_one_or_is_lost_has_every_job_looked_at() {
        let rig = || {
            let (tmp, mut cfg) = rig();
            fs::create_dir_all(cfg.jobs.join(DIR)).unwrap();
            fs::write(cfg.jobs.join(SEEDED), seeded_for(&cfg)).unwrap();
            fs::write(cfg.jobs.join(DIR).join("parked"), "").unwrap();
            // Settled as far as the index knows; only the watch file named it.
            fs::create_dir_all(cfg.jobs.join("watched")).unwrap();
            cfg.waits = Some(cfg.jobs.with_file_name("waits.json"));
            (tmp, cfg)
        };
        let looked_at = |cfg: &Config| -> Vec<String> {
            candidates(cfg, &HashSet::new())
                .unwrap()
                .into_iter()
                .collect()
        };
        for broken in [
            None,
            Some("[]"),
            Some("{}"),
            Some(r#"{"items": null}"#),
            Some("{ not json"),
        ] {
            let (_tmp, cfg) = rig();
            assert!(crate::waits::rewatch(&cfg, &["watched"]), "{broken:?}");
            let file = cfg.waits.as_ref().unwrap();
            match broken {
                Some(text) => fs::write(file, text).unwrap(),
                None => fs::remove_file(file).unwrap(),
            }
            assert_eq!(looked_at(&cfg), ["parked", "watched"], "{broken:?}");
        }
        // None written yet: the index's, and no job the watch file's.
        let (_tmp, cfg) = rig();
        assert_eq!(looked_at(&cfg), ["parked"]);
    }

    #[test]
    fn a_settled_job_leaves_the_index_and_a_live_one_stays() {
        let (_tmp, cfg) = rig();
        let log = cfg.jobs.join("../calls");
        let mut cfg = cfg;
        cfg.tools.systemctl = cfg.jobs.join("../systemctl");
        burrow_test::executable(
            &cfg.tools.systemctl,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >>'{}'\ncase \"$*\" in\n*proj-up.service*) echo active ;;\n*LoadState*) echo not-found ;;\n*) echo inactive ;;\nesac\n",
                log.display()
            ),
        );
        for id in ["done", "up", "gone"] {
            fs::create_dir_all(cfg.jobs.join(id)).unwrap();
            track(&cfg, id);
        }
        fs::remove_dir_all(cfg.jobs.join("gone")).unwrap();
        let none = HashSet::new();
        settle(&cfg, "done", &none);
        settle(&cfg, "gone", &none);
        // Up since the pass listed its units: asked again, and kept.
        settle(&cfg, "up", &none);
        let mut left = names(&cfg.jobs.join(DIR)).unwrap();
        left.sort();
        assert_eq!(left, ["up"]);
        // One up in the pass's own list is kept without asking systemd.
        let calls = fs::read_to_string(&log).unwrap_or_default().lines().count();
        settle(&cfg, "up", &["proj-up.service".to_owned()].into());
        assert_eq!(
            fs::read_to_string(&log).unwrap_or_default().lines().count(),
            calls
        );
    }

    #[test]
    fn the_first_pass_seeds_the_index_from_every_folder_once() {
        let (_tmp, cfg) = rig();
        fs::create_dir_all(cfg.jobs.join("settled")).unwrap();
        fs::create_dir_all(cfg.jobs.join("running")).unwrap();
        let up: HashSet<String> = ["proj-running.service".to_owned()].into();
        assert!(indexed(&cfg).unwrap().is_none());
        candidates(&cfg, &up).unwrap();
        assert_eq!(indexed(&cfg).unwrap().unwrap(), ["running"]);
        // Seeded once: a job that turns up later is the writers' to add.
        fs::create_dir_all(cfg.jobs.join("later")).unwrap();
        candidates(&cfg, &HashSet::new()).unwrap();
        assert_eq!(indexed(&cfg).unwrap().unwrap(), ["running"]);
        // Another proj (a switch, or one reverted to that kept no index):
        // seeded again, once, finding what it left.
        let mut other = cfg.clone();
        other.me = cfg.me.with_file_name("other-proj");
        assert!(indexed(&other).unwrap().is_none());
        let park = crate::policy::path(&Job::new(&cfg, "later"), "park");
        fs::create_dir_all(park.parent().unwrap()).unwrap();
        fs::write(park, "{}").unwrap();
        candidates(&other, &HashSet::new()).unwrap();
        assert_eq!(indexed(&other).unwrap().unwrap(), ["later", "running"]);
    }

    #[test]
    fn a_pass_indexes_a_held_job_a_writer_left_out() {
        let (_tmp, cfg) = rig();
        let job = Job::new(&cfg, "parked");
        fs::create_dir_all(crate::policy::path(&job, "park").parent().unwrap()).unwrap();
        fs::create_dir_all(&job.dir).unwrap();
        fs::write(crate::policy::path(&job, "park"), "{}").unwrap();
        fs::create_dir_all(cfg.jobs.join(DIR)).unwrap();
        settle(&cfg, "parked", &HashSet::new());
        assert!(cfg.jobs.join(DIR).join("parked").exists());
    }

    fn parked(cfg: &Config, id: &str) {
        let job = Job::new(cfg, id);
        fs::create_dir_all(crate::policy::path(&job, "park").parent().unwrap()).unwrap();
        fs::create_dir_all(&job.dir).unwrap();
        fs::write(crate::policy::path(&job, "park"), "{}").unwrap();
    }

    #[test]
    fn a_seed_that_couldnt_read_every_folder_isnt_kept() {
        let (_tmp, cfg) = rig();
        parked(&cfg, "parked");
        burrow_test::permissions(&cfg.jobs, 0o300);
        if fs::read_dir(&cfg.jobs).is_ok() {
            burrow_test::permissions(&cfg.jobs, 0o755);
            return; // running as root: nothing is unreadable
        }
        let failed = candidates(&cfg, &HashSet::new());
        burrow_test::permissions(&cfg.jobs, 0o755);
        assert!(failed.is_err(), "{failed:?}");
        assert!(
            !cfg.jobs.join(SEEDED).exists(),
            "an incomplete seed was kept"
        );
        // Readable again: the next pass seeds it, and finds the park.
        let got: Vec<_> = candidates(&cfg, &HashSet::new())
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(got, ["parked"]);
    }

    #[test]
    fn an_entry_a_writer_couldnt_add_drops_the_seed() {
        let (_tmp, cfg) = rig();
        candidates(&cfg, &HashSet::new()).unwrap();
        assert!(cfg.jobs.join(SEEDED).exists());
        parked(&cfg, "parked");
        let dir = cfg.jobs.join(DIR);
        burrow_test::permissions(&dir, 0o500);
        if fs::write(dir.join("probe"), "").is_ok() {
            burrow_test::permissions(&dir, 0o755);
            return; // running as root: nothing is unwritable
        }
        track(&cfg, "parked");
        burrow_test::permissions(&dir, 0o755);
        assert!(
            !cfg.jobs.join(SEEDED).exists(),
            "the index was trusted short"
        );
        // The next pass walks every folder again, and finds the park.
        let got: Vec<_> = candidates(&cfg, &HashSet::new())
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(got, ["parked"]);
    }
}
