//! `burrow-proof work CONFIG ID`, a run's worker: the process its unit
//! (`UNIT@ID.service`) starts, as the worker's own user, which can read
//! the producer's mirrors and the run's folder but never its key, its
//! records or its GitHub App. It does one check's work on one commit and
//! says how it came out by its exit alone, which systemd keeps for the
//! producer ([`crate::producer`]):
//!
//! - a proof: [`PASSED`] or [`FAILED`], the check's verdict; anything else
//!   is the machine failing, never a verdict;
//! - a prepare: [`PASSED`] when it's ready and proving it needs no slot
//!   (every output is built already), [`FAILED`] when it's ready and
//!   proving it builds; anything else, not ready.
//!
//! What it prints goes to the run's log, which the producer hashes into
//! the statement it signs. Its last `burrow-proof:` line says why, when it
//! exits [`BROKE`], and the producer passes that on.
//!
//! A `Build` recipe is its flake attribute's derivation at the commit, as
//! the steward works it out (no import from derivation, no flake config),
//! evaluated (once for a prepare and its proof, [`crate::prepared`]) and
//! realised in a heavy slot. A `Run` recipe is its command line (a program
//! and its arguments, as the flow's settings give it), in a fresh clone of
//! the commit, in a fence of its own.
use crate::blame::{self, Blame};
use crate::fence::Fence;
use crate::inputs;
use crate::plugin::Bench;
use crate::verdict;
use conary_github::flow::Recipe;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::ops::Deref;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Condvar, Mutex};

/// A proof that passed, or inputs ready with no slot needed.
pub const PASSED: u8 = 0;
/// A proof that failed, or inputs ready with a slot needed.
pub const FAILED: u8 = 1;
/// The machine failing: no verdict, nothing ready.
pub const BROKE: u8 = 2;

/// What a run is: the producer writes it, and the worker only reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub mode: Mode,
    pub repo: String,
    pub head: String,
    pub tree: String,
    /// The check, as the flow's settings name it.
    pub check: String,
    pub recipe: Recipe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Proof,
    Prepare,
}

/// The spec's file in a run's folder.
pub const SPEC: &str = "spec.json";

/// The worker's bench, with its run's home, which every command it
/// starts is given.
struct Worker<'a> {
    bench: Bench<'a>,
    home: PathBuf,
}

impl<'a> Deref for Worker<'a> {
    type Target = Bench<'a>;
    fn deref(&self) -> &Bench<'a> {
        &self.bench
    }
}

/// `text` as the worker's own line in run `id`'s log, which the producer
/// reads why a run broke from: for what ends a worker outside [`work`]
/// (a panic, a fence it can't make).
pub fn note(bench: Bench, id: &str, text: &str) {
    if let Ok(log) = OpenOptions::new().append(true).open(bench.log(id)) {
        let _ = writeln!(&log, "burrow-proof: {text}");
    }
}

/// The words a run's worker holds one heavy slot in, from its first nix
/// call to its end (`heavy ... --`, as the module renders them, with the
/// machine's `--nix-jobs`): a `Build` recipe's run, on a machine with
/// heavy, when it isn't `in_slot` already. None: it works as it is, and a
/// run whose spec doesn't read says so in [`work`].
pub fn slot(bench: Bench, id: &str, in_slot: bool) -> Option<Vec<String>> {
    if in_slot {
        return None;
    }
    let heavy = bench.heavy?;
    let spec: Spec = serde_json::from_slice(&fs::read(bench.run(id).join(SPEC)).ok()?).ok()?;
    matches!(spec.recipe, Recipe::Build(_)).then(|| heavy.to_vec())
}

/// A held worker's exits are its own plus this, which neither heavy nor
/// a shell gives (heavy fails with 1, 2, 75, 126, 127 or a signal's), so
/// heavy's own failing is never read as the worker's verdict.
pub const HELD: u8 = 40;

/// What tells a worker it's held, so it exits [`held`].
pub const HELD_ENV: &str = "BURROW_PROOF_HELD";

/// A worker's exit as it leaves: plus [`HELD`] when [`hold`] started it.
pub fn held(code: u8, is_held: bool) -> u8 {
    if is_held { HELD + code } else { code }
}

/// `exe work CONFIG ID` again, under `heavy` (from [`slot`]), which holds
/// its slot until that ends: its exit, when it's one of the worker's own
/// (as [`held`] gives it), and else [`BROKE`] (heavy's own failing, or a
/// signal), said in its log.
pub fn hold(bench: Bench, id: &str, heavy: &[String], exe: &Path, config: &Path) -> u8 {
    hold_as(bench, id, heavy, exe, "work", config)
}

/// Like [`hold`], passing `verb` (for example `"work"` or `"build"`) to `exe`.
pub fn hold_as(
    bench: Bench,
    id: &str,
    heavy: &[String],
    exe: &Path,
    verb: &str,
    config: &Path,
) -> u8 {
    let Some((program, words)) = heavy.split_first() else {
        return BROKE;
    };
    let status = Command::new(program)
        .args(words)
        .arg(exe)
        .arg(verb)
        .arg(config)
        .arg(id)
        .env(HELD_ENV, "1")
        .stdin(Stdio::null())
        .status();
    let why = match status {
        Ok(s) => match s.code().and_then(|c| u8::try_from(c).ok()) {
            Some(c) if (HELD..=HELD + BROKE).contains(&c) => return c - HELD,
            Some(c) => format!("its heavy slot ended with {c}, not one of its worker's own exits"),
            None => format!("its heavy slot ended {s}"),
        },
        Err(e) => format!("can't take a heavy slot: {e}"),
    };
    note(bench, id, &why);
    BROKE
}

/// Run `id`'s work on `bench`, each command fenced by `fence`: its exit.
pub fn work(bench: Bench, id: &str, fence: &mut dyn Fence) -> u8 {
    let cfg = Worker {
        bench,
        home: bench.home(id),
    };
    let ended = within(&cfg, id, fence);
    let _ = fs::remove_dir_all(&cfg.home);
    ended
}

fn within(cfg: &Worker, id: &str, fence: &mut dyn Fence) -> u8 {
    // Its log, which the producer made in the run's folder: the worker
    // writes it and can't swap it for anything else.
    let log = match OpenOptions::new().append(true).open(cfg.log(id)) {
        Ok(log) => log,
        Err(e) => {
            eprintln!("burrow-proof: {}: {e}", cfg.log(id).display());
            return BROKE;
        }
    };
    let note = |text: &str| {
        let _ = writeln!(&log, "burrow-proof: {text}");
    };
    let spec: Spec = match fs::read(cfg.run(id).join(SPEC))
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
    {
        Ok(spec) => spec,
        Err(e) => {
            note(&format!("its spec doesn't read: {e}"));
            return BROKE;
        }
    };
    let _ = fs::remove_dir_all(&cfg.home);
    if let Err(e) = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cfg.home)
    {
        note(&format!("can't make its home: {e}"));
        return BROKE;
    }
    let mirror = cfg.repo(id);
    let tree = git(cfg, &mirror)
        .args(["rev-parse", "--verify", "-q"])
        .arg(format!("{}^{{tree}}", spec.head))
        .output();
    match tree {
        Ok(o) if o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == spec.tree => {}
        _ => {
            note(&format!(
                "{} isn't in the mirror with tree {}",
                spec.head, spec.tree
            ));
            return BROKE;
        }
    }
    note(&format!("{} on {} at {}", spec.check, spec.repo, spec.head));
    match (&spec.recipe, spec.mode) {
        (Recipe::Build(_), _) if cfg.nix.is_none() => {
            note("this worker builds no flake: it has no Nix");
            BROKE
        }
        // A proof whose prepare evaluated its derivation realises that one.
        (Recipe::Build(attr), mode) => match crate::prepared::taken(&cfg.run(id), &log, |drv| {
            invalid(cfg, &[drv.to_owned()], &log).is_ok_and(|gone| gone.is_empty())
        })
        .map_or_else(|| derivation(cfg, &spec, &mirror, attr, &log), Ok)
        {
            Ok(drv) if mode == Mode::Proof => realise(cfg, &drv, &log),
            Ok(drv) => prepare(cfg, &drv, &log),
            // The PR's own flake doesn't evaluate: the proof's verdict.
            // A prepare never gives one; it's ready, and the proof decides.
            Err((why, Blame::Pr)) if mode == Mode::Proof => {
                note(&format!("its evaluation failed: {why}"));
                FAILED
            }
            Err((why, _)) => {
                note(&why);
                BROKE
            }
        },
        (Recipe::Run(_), Mode::Prepare) => FAILED,
        (Recipe::Run(argv), Mode::Proof) => run(cfg, id, &spec, argv, fence, &log),
        (Recipe::Job(_), _) => {
            note("a job is a model's work, never a proof's");
            BROKE
        }
    }
}

/// `program`, in the run's home, with nothing to read.
fn command(cfg: &Worker, program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(program);
    c.env("HOME", &cfg.home).stdin(Stdio::null());
    c
}

fn git(cfg: &Worker, dir: &Path) -> Command {
    let mut c = command(cfg, cfg.git);
    c.arg("-C").arg(dir);
    c
}

/// `program` in nix's programs' directory.
fn nix(cfg: &Worker, program: &str) -> Command {
    command(cfg, nix_program(cfg, program))
}

/// `program`'s path in nix's programs' directory, which a worker that
/// builds has (`within` refuses a build to one without).
fn nix_program(cfg: &Worker, program: &str) -> PathBuf {
    cfg.nix.unwrap_or(Path::new("/")).join(program)
}

#[derive(Clone, Copy)]
struct EvalWatch<'a> {
    lease: &'a burrow_process::eval_reserve::LeaseGuard,
    room: &'a (dyn Fn() -> Result<i128, String> + Sync),
    headroom: i128,
}

fn watch_eval_pressure(
    pid: u32,
    watch: EvalWatch<'_>,
    state: &(Mutex<bool>, Condvar),
    peak: &Mutex<i128>,
    pressure_stop: &Mutex<Option<String>>,
) {
    let (lock, cvar) = state;
    let mut reaped = lock.lock().unwrap();
    while !*reaped {
        drop(reaped);
        let h = burrow_process::eval_reserve::read_tree_rss_bytes(pid);
        {
            let mut p = peak.lock().unwrap();
            *p = (*p).max(h);
        }
        watch.lease.update_actual(h);
        let stop_msg = match (watch.room)() {
            Ok(room) if room < watch.headroom => Some(format!(
                "stopped under memory pressure ({} MiB free < {} MiB floor, rss {} MiB)",
                room >> 20,
                watch.headroom >> 20,
                h >> 20,
            )),
            _ => None,
        };
        reaped = lock.lock().unwrap();
        if *reaped {
            break;
        }
        if let Some(msg) = stop_msg {
            *pressure_stop.lock().unwrap() = Some(msg);
            burrow_process::kill_tree(pid);
            break;
        }
        let (g, _) = cvar
            .wait_timeout(reaped, std::time::Duration::from_millis(200))
            .unwrap();
        reaped = g;
    }
}

fn wait_child_observed(
    child: &mut Child,
    state: &(Mutex<bool>, Condvar),
    watched: bool,
) -> std::io::Result<ExitStatus> {
    if !watched {
        let res = child.wait();
        *state.0.lock().unwrap() = true;
        state.1.notify_all();
        return res;
    }
    loop {
        let waited = {
            let mut reaped = state.0.lock().unwrap();
            match child.try_wait() {
                Ok(Some(status)) => {
                    *reaped = true;
                    state.1.notify_all();
                    Some(Ok(status))
                }
                Err(e) => {
                    *reaped = true;
                    state.1.notify_all();
                    Some(Err(e))
                }
                Ok(None) => None,
            }
        };
        if let Some(res) = waited {
            return res;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// What `command` printed, its errors going to `log`, or why it failed:
/// how it exited, and the line of its errors that says why.
pub(crate) fn read(command: Command, log: &File) -> Result<String, String> {
    output(command, log)
        .map(|(printed, _)| printed)
        .map_err(|f| f.why)
}

/// A command that failed: why, in a line, its exit code (none: a signal,
/// or it didn't start) and the end of what it said ([`stream`]).
pub(crate) struct Failed {
    pub why: String,
    pub code: Option<i32>,
    pub said: String,
}

/// What `command` printed and the end of what it said, which goes to
/// `log` whole as it says it, or how it failed.
fn output(command: Command, log: &File) -> Result<(String, String), Failed> {
    output_with_lease(command, log, None)
}

fn output_with_lease(
    mut command: Command,
    log: &File,
    watch: Option<EvalWatch<'_>>,
) -> Result<(String, String), Failed> {
    let program = Path::new(command.get_program())
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let failed = |e: std::io::Error| Failed {
        why: format!("{program}: {e}"),
        code: None,
        said: String::new(),
    };
    if watch.is_some() {
        command.process_group(0);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    let pid = child.id();
    // Its errors go to the log as it says them, and only their end is
    // kept: a PR's flake may say any amount.
    let errors = child.stderr.take();
    let to = log.try_clone().map_err(failed)?;
    let err_thread = std::thread::spawn(move || errors.map(|e| stream(e, to)).unwrap_or_default());
    let state = (Mutex::new(false), Condvar::new());
    let peak = Mutex::new(burrow_process::eval_reserve::read_tree_rss_bytes(pid));
    let pressure_stop = Mutex::new(None::<String>);
    let (stdout_res, said, wait_res) = std::thread::scope(|scope| {
        let tracker = watch.map(|w| {
            let state = &state;
            let peak = &peak;
            let pressure_stop = &pressure_stop;
            scope.spawn(move || watch_eval_pressure(pid, w, state, peak, pressure_stop))
        });
        let mut printed = Vec::new();
        let stdout_res = if let Some(mut out) = child.stdout.take() {
            out.read_to_end(&mut printed).map(|_| printed)
        } else {
            Ok(printed)
        };
        let wait_res = wait_child_observed(&mut child, &state, watch.is_some());
        if let Some(t) = tracker {
            let _ = t.join();
        }
        let said = err_thread.join().unwrap_or_default();
        (stdout_res, said, wait_res)
    });
    let peak_bytes = *peak.lock().unwrap();
    let pressure = pressure_stop.into_inner().unwrap();
    let printed = stdout_res.map_err(failed);
    let status = wait_res.map_err(failed);
    let succeeded =
        pressure.is_none() && printed.is_ok() && status.as_ref().is_ok_and(|s| s.success());
    if let Some(w) = watch
        && (succeeded || peak_bytes > burrow_process::eval_reserve::RESERVE)
    {
        w.lease.record_peak(peak_bytes);
    }
    if let Some(msg) = pressure {
        return Err(Failed {
            why: format!("{program}: {msg}"),
            code: None,
            said,
        });
    }
    let printed = printed?;
    let status = status?;
    if !status.success() {
        return Err(Failed {
            why: match last_error(&said) {
                Some(line) => format!("{program} {status}: {line}"),
                None => format!("{program} {status}"),
            },
            code: status.code(),
            said,
        });
    }
    Ok((String::from_utf8_lossy(&printed).trim().to_owned(), said))
}

/// How much of what a command says is kept for why it failed.
const SAID: usize = 1 << 16;

/// What `from` says, written to `log` as it comes: its last [`SAID`]
/// bytes, from the first whole line in them.
pub(crate) fn stream(mut from: impl Read, mut log: File) -> String {
    let mut kept = std::collections::VecDeque::new();
    let mut buf = vec![0; 1 << 16];
    let mut cut = false;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let _ = log.write_all(&buf[..n]);
        kept.extend(&buf[..n]);
        if kept.len() > SAID {
            kept.drain(..kept.len() - SAID);
            cut = true;
        }
    }
    let text = String::from_utf8_lossy(kept.make_contiguous()).into_owned();
    match text.split_once('\n') {
        Some((_, rest)) if cut => rest.to_owned(),
        _ => text,
    }
}

/// The line of what a command said that says why it failed: its last
/// `error: ...` with words after it (nix ends a trace with one), or else
/// its last line with any.
pub(crate) fn last_error(said: &str) -> Option<&str> {
    let lines = || said.lines().map(str::trim).filter(|l| !l.is_empty());
    lines()
        .rfind(|l| {
            l.strip_prefix("error:")
                .is_some_and(|rest| !rest.trim().is_empty())
        })
        .or_else(|| lines().next_back())
}

/// The check's derivation: its flake attribute at the commit, as the
/// mirror has it under `refs/proof/HEAD`.
fn derivation(
    cfg: &Worker,
    spec: &Spec,
    mirror: &Path,
    attr: &str,
    log: &File,
) -> Result<String, (String, Blame)> {
    let pool = burrow_process::eval_reserve::Pool::machine_for_key(format!(
        "proof:{}:{}",
        spec.repo, spec.check
    ));
    let cap = burrow_process::eval_reserve::host_room_and_capacity()
        .ok()
        .and_then(|(_, c)| c);
    let headroom = burrow_process::eval_reserve::watch_floor(cap, true);
    derivation_in(
        cfg.bench,
        &cfg.home,
        spec,
        mirror,
        attr,
        log,
        &pool,
        || burrow_process::eval_reserve::host_room_and_capacity().map(|(r, _)| r),
        headroom,
        burrow_process::eval_reserve::max_wait(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn derivation_in(
    bench: Bench<'_>,
    home: &Path,
    spec: &Spec,
    mirror: &Path,
    attr: &str,
    log: &File,
    pool: &burrow_process::eval_reserve::Pool,
    room_fn: impl Fn() -> Result<i128, String> + Sync,
    headroom: i128,
    wait: std::time::Duration,
) -> Result<String, (String, Blame)> {
    let cfg = Worker {
        bench,
        home: home.to_path_buf(),
    };
    let machine = |why: String| (why, Blame::Machine);
    let at = mirror
        .to_str()
        .filter(|p| p.bytes().all(crate::plain))
        .ok_or_else(|| machine(format!("{} isn't a plain path", mirror.display())))?;
    if attr.is_empty()
        || !attr
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(machine(format!("{attr:?} isn't a flake attribute")));
    }
    let flake = format!(
        "git+file://{at}?ref=refs/proof/{head}&rev={head}",
        head = spec.head
    );
    let url = format!("{flake}#{attr}.drvPath");
    let argv = [
        nix_program(&cfg, "nix").to_string_lossy().into_owned(),
        "--extra-experimental-features".into(),
        "nix-command flakes".into(),
        "eval".into(),
        "--raw".into(),
        "--option".into(),
        "allow-import-from-derivation".into(),
        "false".into(),
        "--option".into(),
        "accept-flake-config".into(),
        "false".into(),
        "--option".into(),
        "pure-eval".into(),
        "true".into(),
        "--no-update-lock-file".into(),
        url,
    ];
    let stop = std::sync::atomic::AtomicBool::new(false);
    let lease = pool
        .acquire_blocking(&room_fn, headroom, &stop, wait)
        .map_err(|e| machine(format!("eval reservation failed: {e}")))?;
    // Named in what it says by its commit, not the run's folder: why it
    // failed is the producer's to pass on (producer.rs). Whose failing it
    // is, the PR's or the machine's, is the blame table's (blame.rs).
    let (drv, _) = output_with_lease(
        heavy(&cfg, &argv),
        log,
        lease.as_ref().map(|lease| EvalWatch {
            lease,
            room: &room_fn,
            headroom,
        }),
    )
    .map_err(|f| {
        (
            f.why.replace(&flake, &spec.head),
            blame::eval(f.code, &f.said),
        )
    })?;
    drop(lease);
    if !drv.starts_with('/') || !drv.ends_with(".drv") {
        return Err(machine(format!(
            "{attr} evaluated to {drv:?}, not a derivation"
        )));
    }
    Ok(drv)
}

/// `argv` in the machine's heavy slot, if it has one.
fn heavy(cfg: &Worker, argv: &[String]) -> Command {
    let words: Vec<String> = cfg
        .heavy
        .into_iter()
        .flatten()
        .cloned()
        .chain(argv.iter().cloned())
        .collect();
    let mut c = command(cfg, &words[0]);
    c.args(&words[1..]);
    c
}

fn outputs(cfg: &Worker, drvs: &[String], log: &File) -> Result<Vec<String>, String> {
    let mut c = nix(cfg, "nix-store");
    c.args(["--query", "--outputs"]).args(drvs);
    Ok(read(c, log)?
        .split_whitespace()
        .map(str::to_owned)
        .collect())
}

/// Which of `paths` aren't valid in the store.
fn invalid(cfg: &Worker, paths: &[String], log: &File) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Ok(vec![]);
    }
    let mut c = nix(cfg, "nix-store");
    c.args(["--check-validity", "--print-invalid"]).args(paths);
    Ok(read(c, log)?
        .split_whitespace()
        .map(str::to_owned)
        .collect())
}

/// Ready the derivation: [`PASSED`] when its outputs are all built
/// already, so proving it needs no slot; else what prepare builds ahead of
/// it ([`ahead`]: no VM test) built, and [`FAILED`], ready for a proof that
/// needs one; ready, its log ends with its derivation, for its proof
/// ([`crate::prepared`]). Anything failing is [`BROKE`], saying its
/// derivation included, which the producer answers as ready all the same:
/// the proof decides.
fn prepare(cfg: &Worker, drv: &str, log: &File) -> u8 {
    let ready = || -> Result<u8, String> {
        let outs = outputs(cfg, &[drv.to_owned()], log)?;
        if invalid(cfg, &outs, log)?.is_empty() {
            return Ok(PASSED);
        }
        let built = ahead(cfg, drv, log)?;
        if built.is_empty() {
            return Ok(FAILED);
        }
        let realise = [
            nix_program(cfg, "nix-store").to_string_lossy().into_owned(),
            "--realise".into(),
        ];
        let mut c = heavy(cfg, &[&realise[..], &built[..]].concat());
        c.stdout(Stdio::null());
        output(c, log)
            .map(|_| FAILED)
            .map_err(|f| format!("its inputs didn't build: {}", f.why))
    };
    let ready = ready().and_then(|code| {
        crate::prepared::say(log, drv)
            .map(|()| code)
            .map_err(|e| format!("its derivation can't be said in its log: {e}"))
    });
    ready.unwrap_or_else(|why| {
        let _ = writeln!(&mut &*log, "burrow-proof: not ready: {why}");
        BROKE
    })
}

/// The derivations prepare builds ahead of `drv`'s proof: those of its
/// unbuilt inputs that are no VM derivation and hold none
/// ([`crate::inputs`]), as a dry run and the store's own description of
/// each say.
fn ahead(cfg: &Worker, drv: &str, log: &File) -> Result<Vec<String>, String> {
    let pending = dry_run(cfg, drv, log)?;
    let store = Path::new(drv)
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(|| format!("{drv} isn't in a store"))?;
    let listed: Vec<&String> = pending.iter().collect();
    let mut shown = BTreeMap::new();
    for batch in listed.chunks(SHOW_BATCH) {
        let mut c = nix(cfg, "nix");
        c.args([
            "--extra-experimental-features",
            "nix-command",
            "derivation",
            "show",
        ])
        .args(batch);
        shown.extend(inputs::entries(&read(c, log)?, store)?);
    }
    inputs::select(&[drv.to_owned()], &pending, &shown, store)
}

/// What a dry run of `drv` says it would build, read a line at a time as
/// it says it (to `log` as well), however long its plan: never only the
/// end of it, which [`output`] keeps.
fn dry_run(cfg: &Worker, drv: &str, log: &File) -> Result<BTreeSet<String>, String> {
    let mut c = nix(cfg, "nix-store");
    c.args([
        "--realise",
        "--dry-run",
        "--option",
        "substitute",
        "false",
        drv,
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    let failed = |e: std::io::Error| format!("nix-store: {e}");
    let mut child = c.spawn().map_err(failed)?;
    let mut plan = inputs::Plan::default();
    let mut error = None;
    if let Some(said) = child.stderr.take() {
        let mut to = log.try_clone().map_err(failed)?;
        for line in BufReader::new(said).split(b'\n') {
            let Ok(line) = line else { break };
            let _ = to.write_all(&line).and_then(|()| to.write_all(b"\n"));
            let text = String::from_utf8_lossy(&line);
            plan.line(&text);
            if text.trim_start().starts_with("error:") {
                error = Some(text.trim().to_owned());
            }
        }
    }
    let status = child.wait().map_err(failed)?;
    if !status.success() {
        return Err(match error {
            Some(line) => format!("nix-store {status}: {line}"),
            None => format!("nix-store {status}"),
        });
    }
    Ok(plan.pending)
}

/// Derivations a `nix derivation show` is asked for at once, well under
/// the argument limit.
const SHOW_BATCH: usize = 500;

/// The derivation realised in a heavy slot: [`PASSED`] once its outputs
/// are valid, [`FAILED`] when a builder in its closure ran and failed.
/// Nothing roots them (the unit's paths are its own, which the daemon
/// can't see), so outputs collected before they're checked are no verdict.
fn realise(cfg: &Worker, drv: &str, log: &File) -> u8 {
    let note = |text: &str| {
        let _ = writeln!(&mut &*log, "burrow-proof: {text}");
    };
    let argv = [
        nix_program(cfg, "nix-store").to_string_lossy().into_owned(),
        "--realise".into(),
        drv.into(),
    ];
    let Ok(out) = log.try_clone() else {
        return BROKE;
    };
    // What it says goes to the log, and is read: through the daemon its
    // exit is 1 however the build failed.
    let said = heavy(cfg, &argv)
        .stdout(out)
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            let mut said = Vec::new();
            if let Some(mut err) = child.stderr.take() {
                err.read_to_end(&mut said)?;
            }
            Ok((child.wait()?, said))
        });
    let (status, said) = match said {
        Ok((status, said)) => (status, String::from_utf8_lossy(&said).into_owned()),
        Err(e) => {
            note(&format!("can't build: {e}"));
            return BROKE;
        }
    };
    let _ = (&*log).write_all(said.as_bytes());
    if status.success() {
        return match outputs(cfg, &[drv.to_owned()], log).and_then(|o| invalid(cfg, &o, log)) {
            Ok(missing) if missing.is_empty() => PASSED,
            Ok(missing) => {
                note(&format!(
                    "built, but not in the store: {}",
                    missing.join(", ")
                ));
                BROKE
            }
            Err(why) => {
                note(&why);
                BROKE
            }
        };
    }
    match failed(&said, |drv| fs::read_to_string(drv)) {
        Ok(true) => {
            note(&format!(
                "its build failed: {}",
                last_error(&said).unwrap_or("a builder in it failed")
            ));
            FAILED
        }
        Ok(false) => {
            note(&format!(
                "the build failed with {status}, but no builder did"
            ));
            BROKE
        }
        Err(why) => {
            note(&why);
            BROKE
        }
    }
}

/// Whether what nix said of a failed build is a builder in it failing: one
/// that ran and exited non-zero, and isn't a fixed output's (a fetch,
/// whose failing is the network's), with the disk not full. Anything else
/// is nix or the machine failing, never the check's verdict.
pub(crate) fn failed(
    said: &str,
    read: impl Fn(&str) -> std::io::Result<String>,
) -> Result<bool, String> {
    if said.contains("lack of free disk space") {
        return Ok(false);
    }
    let lines: Vec<&str> = said.lines().map(str::trim).collect();
    for (i, line) in lines.iter().enumerate() {
        let drv = match quoted(line, "Cannot build '") {
            Some(drv)
                if lines.get(i + 1).is_some_and(|next| {
                    next.starts_with("Reason: builder failed with exit code ")
                }) =>
            {
                drv
            }
            _ => continue,
        };
        let text = read(drv).map_err(|e| format!("{drv}: {e}"))?;
        if !fixed(&text).ok_or_else(|| format!("{drv} doesn't read as a derivation"))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The quoted path in `line` after `before`, when it's a derivation's.
fn quoted<'a>(line: &'a str, before: &str) -> Option<&'a str> {
    let (_, rest) = line.split_once(before)?;
    let (drv, _) = rest.split_once('\'')?;
    (drv.starts_with('/') && drv.ends_with(".drv")).then_some(drv)
}

/// Whether a derivation (its ATerm) has a fixed output: each output is
/// `("NAME","PATH","ALGO","HASH")`, and a fixed one's hash isn't empty.
fn fixed(drv: &str) -> Option<bool> {
    let (outputs, _) = drv.strip_prefix("Derive([")?.split_once("],[")?;
    let mut fixed = false;
    for output in outputs.split("),(") {
        let fields: Vec<&str> = output.trim_matches(['(', ')']).split(',').collect();
        let [_, _, _, hash] = fields[..] else {
            return None;
        };
        fixed |= hash != "\"\"";
    }
    Some(fixed)
}

/// The command line in a fresh clone of the commit, in its fence:
/// [`PASSED`] or [`FAILED`] by its exit, and [`BROKE`] when its exit is the
/// machine's.
fn run(
    cfg: &Worker,
    id: &str,
    spec: &Spec,
    argv: &[String],
    fence: &mut dyn Fence,
    log: &File,
) -> u8 {
    let note = |text: &str| {
        let _ = writeln!(&mut &*log, "burrow-proof: {text}");
    };
    let Some((program, args)) = argv.split_first() else {
        note("a run with no command proves nothing");
        return BROKE;
    };
    let tree = cfg.trees.join(id);
    let cloned = (|| -> Result<(), String> {
        let _ = fs::remove_dir_all(&tree);
        let mut c = command(cfg, cfg.git);
        c.args(["clone", "-q", "--shared", "--no-checkout"])
            .arg(cfg.repo(id))
            .arg(&tree);
        read(c, log)?;
        let mut c = git(cfg, &tree);
        c.args(["checkout", "-q", "--detach", &spec.head]);
        // With no network, an LFS file stays its pointer: it can't be
        // fetched.
        if cfg.offline {
            c.env("GIT_LFS_SKIP_SMUDGE", "1");
        }
        read(c, log).map(drop)
    })();
    if let Err(why) = cloned {
        note(&format!("can't make its clone: {why}"));
        let _ = fs::remove_dir_all(&tree);
        return BROKE;
    }
    note(&format!("{}: {}", spec.check, argv.join(" ")));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let exit = fenced(cfg, spec, program, &args, fence, log, &tree);
    // What it left goes before its clone does.
    let ended = match fence.clear(0) {
        Err(e) => {
            note(&format!("can't end what it left: {e}"));
            BROKE
        }
        Ok(()) => match exit.map(|code| (code, verdict(code))) {
            Ok((_, Some(true))) => PASSED,
            Ok((code, Some(false))) => {
                note(&format!("{}: exit {code}", spec.check));
                FAILED
            }
            Ok((code, None)) => {
                note(&format!(
                    "exit {code} is the machine failing, not a verdict"
                ));
                BROKE
            }
            Err(why) => {
                note(&why);
                BROKE
            }
        },
    };
    let _ = fs::remove_dir_all(&tree);
    ended
}

fn fenced(
    cfg: &Worker,
    spec: &Spec,
    program: &str,
    args: &[&str],
    fence: &mut dyn Fence,
    log: &File,
    tree: &Path,
) -> Result<i32, String> {
    let mut c = fence
        .around(0, Path::new(program), args)
        .map_err(|e| format!("can't make its fence: {e}"))?;
    let (out, err) = (log.try_clone(), log.try_clone());
    let (Ok(out), Ok(err)) = (out, err) else {
        return Err("can't hand it its log".into());
    };
    let status = c
        .current_dir(tree)
        .env("HOME", &cfg.home)
        .env("PROOF_REPO", &spec.repo)
        .env("PROOF_HEAD", &spec.head)
        .env("PROOF_CHECK", &spec.check)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .status()
        .map_err(|e| format!("can't start {program}: {e}"))?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or_default()))
}
