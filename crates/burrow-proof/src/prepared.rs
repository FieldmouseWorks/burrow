//! A `Build` check's derivation, from its prepare to its proof. Evaluating a
//! check's flake attribute takes an eval reservation and can take minutes,
//! and a ready prepare has just done it for the same commit, check and
//! recipe: its proof realises that derivation rather than evaluate it again.
//!
//! A worker reaches no one but its producer, and only through its log,
//! where the flake's own traces and its builders' output go too. So a ready
//! prepare says its derivation as its log's very last line ([`say`]), once
//! every command it ran has ended, and the producer takes it from there
//! alone ([`said`]): no line written before it is the last. A prepare that
//! can't write it whole broke, and nothing is taken from its log. The producer
//! keeps it ([`Prepared`]) and hands it to the check's proof as a file of
//! that run's folder ([`hand`]), which only the producer writes. The proof's
//! worker realises it while the store still has it (work.rs), and evaluates
//! the check again when it hasn't (a garbage collection took it) or when
//! nothing was handed (no prepare came first, or the producer restarted).
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Mutex;

/// The file in a proof run's folder that holds the derivation its prepare
/// evaluated.
pub const FILE: &str = "drv";

/// How a ready prepare's last line begins: its derivation follows.
const SAID: &str = "burrow-proof: derivation ";

/// How many checks' derivations the producer keeps: the oldest goes first.
const KEPT: usize = 256;

/// The longest last line [`said`] reads.
const TAIL: u64 = 4096;

/// `drv` as a ready prepare's last word in its log: a line of its own,
/// whatever the command before it left unended, written whole in one write
/// and synced, or an error. A prepare that can't say it isn't ready, since
/// what ends its log then is whatever the PR's own output left there.
pub fn say(log: &File, drv: &str) -> std::io::Result<()> {
    let mut log = log;
    log.write_all(format!("\n{SAID}{drv}\n").as_bytes())?;
    log.sync_data()
}

/// The derivation the log at `path` ends with, when its last line is a
/// ready prepare's own ([`say`]): none when anything else ends it.
pub fn said(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let text = String::from_utf8_lossy(&tail);
    let text = text.strip_suffix('\n')?;
    // A line that began before the end it reads could be anything's.
    let last = match text.rsplit_once('\n') {
        Some((_, last)) => last,
        None if len <= TAIL => text,
        None => return None,
    };
    last.strip_prefix(SAID)
        .filter(|drv| derivation(drv))
        .map(str::to_owned)
}

/// Whether `drv` reads as a derivation's store path: absolute, a `.drv`, no
/// `..`, and in words a unit's command line takes as they are.
pub fn derivation(drv: &str) -> bool {
    drv.starts_with('/')
        && drv.ends_with(".drv")
        && drv.bytes().all(crate::plain)
        && !drv.split('/').any(|part| part == "..")
}

/// Hands `drv` to the proof whose run folder is `dir`, as the producer lays
/// out its spec: its own file, which the worker's group reads.
pub fn hand(dir: &Path, drv: &str) -> Result<(), String> {
    let path = dir.join(FILE);
    let at = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(at)?;
    file.set_permissions(fs::Permissions::from_mode(0o640))
        .and_then(|()| file.write_all(drv.as_bytes()))
        .and_then(|()| file.sync_all())
        .map_err(at)
}

/// The derivation the producer handed the run whose folder is `dir`, if it
/// handed one that reads as one.
pub fn handed(dir: &Path) -> Option<String> {
    let drv = fs::read_to_string(dir.join(FILE)).ok()?;
    derivation(&drv).then_some(drv)
}

/// The derivation handed the proof whose run folder is `dir`, while the
/// store still has it, as `kept` says, said in its `log` either way: none,
/// and the proof evaluates its own.
pub fn taken(dir: &Path, log: &File, kept: impl FnOnce(&str) -> bool) -> Option<String> {
    let drv = handed(dir)?;
    let kept = kept(&drv);
    let said = if kept {
        "its derivation, as its prepare evaluated it"
    } else {
        "the store can't show its prepare's derivation, so it evaluates the check again"
    };
    let _ = writeln!(&mut &*log, "burrow-proof: {said}: {drv}");
    kept.then_some(drv)
}

/// The derivations ready prepares said, by their check's key (the strike
/// key: repo, head, check and recipe), for the proofs that follow them.
#[derive(Default)]
pub struct Prepared(Mutex<VecDeque<(String, String)>>);

impl Prepared {
    /// Keeps `drv` for `key`, in place of what it kept for it before.
    pub fn keep(&self, key: &str, drv: String) {
        let mut kept = self.0.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|(k, _)| k != key);
        kept.push_back((key.to_owned(), drv));
        while kept.len() > KEPT {
            kept.pop_front();
        }
    }

    /// The derivation kept for `key`, if any.
    pub fn get(&self, key: &str) -> Option<String> {
        let kept = self.0.lock().unwrap_or_else(|e| e.into_inner());
        kept.iter()
            .find(|(k, _)| k == key)
            .map(|(_, drv)| drv.clone())
    }
}
