//! The shared gate and negative runner, and gate-reuse's lookup. Delivered
//! from the Nix store at the workflow's pinned commit.
mod attest;
mod build;
mod builds;
mod drvs;
mod gate;
mod join;
mod join_cli;
mod leg;
mod memory;
mod negative;
mod plan;
mod planner;
mod reserve;
mod result;
#[cfg(test)]
mod result_tests;
mod retry;
mod reuse;
mod shared;
mod single;
mod snapshot;
mod source;
mod verdict;

use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use verdict::{failed, judged};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
fn err(s: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    s.into().into()
}
fn var(k: &str) -> String {
    env::var(k).unwrap_or_default()
}
fn temp() -> PathBuf {
    PathBuf::from(var("RUNNER_TEMP"))
}
/// Where git finds a repository, when the environment says: once gate-reuse's
/// private source is entered, no command inherits these (source.rs).
const GIT_LOCATIONS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];
static PRIVATE_SOURCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn cmd(p: &str, args: &[&str]) -> Command {
    let mut c = Command::new(p);
    c.args(args);
    if PRIVATE_SOURCE.load(std::sync::atomic::Ordering::SeqCst) {
        for k in GIT_LOCATIONS {
            c.env_remove(k);
        }
    }
    c
}
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}
fn output(mut c: Command) -> Result<Output> {
    Ok(c.output()?)
}
fn program(c: &Command) -> String {
    c.get_program().to_string_lossy().into_owned()
}
fn checked(c: Command) -> Result<Vec<u8>> {
    let program = program(&c);
    let o = output(c)?;
    if !o.status.success() {
        io::stderr().write_all(&o.stderr)?;
        return Err(err(format!("{program}: command failed: {}", o.status)));
    }
    Ok(o.stdout)
}
// Git paths and config values may themselves end in whitespace, including
// newlines. Remove exactly the command's output terminator, never path data.
fn text_output(bytes: Vec<u8>) -> Result<String> {
    let mut text = String::from_utf8(bytes)?;
    if text.ends_with('\n') {
        text.pop();
    }
    Ok(text)
}
fn string(c: Command) -> Result<String> {
    text_output(checked(c)?)
}
#[cfg(test)]
fn run(mut c: Command) -> Result<bool> {
    let status = c.status()?;
    Ok(verdict::passed(&program(&c), status).unwrap_or_else(|e| {
        verdict::broke(&*e);
        false
    }))
}
fn save(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    fs::write(path, bytes).map_err(|e| err(format!("couldn't write {}: {e}", path.display())))
}
/// A command whose stderr goes where its stdout does: one pipe, in the
/// order it said them.
fn merged(p: &str, args: &[&str]) -> Command {
    let mut c = cmd("bash", &["-c", "exec \"$@\" 2>&1", "bash", p]);
    c.args(args);
    c
}
/// How a command [`tee`] ran ended: its exit code and the last it said.
struct Ended {
    code: i32,
    last: String,
}
/// Run it, copying each line it says to `out` and to `log` as it comes, so a
/// long build is watched as it goes and its log kept whole. One that can't
/// be written doesn't stop the other, or the command, which is always read
/// to its end and waited for; then that's the error.
fn tee(c: Command, log: &mut dyn Write, out: &mut dyn Write) -> Result<Ended> {
    tee_with(c, log, out, &|_| {}, &|_| {})
}
/// [`tee`], telling `started` the command's process once it runs, and
/// `ended` once it has said all it will and before it's reaped, so its pid
/// can't be another process's in between.
fn tee_with(
    mut c: Command,
    log: &mut dyn Write,
    out: &mut dyn Write,
    started: &dyn Fn(u32),
    ended: &dyn Fn(u32),
) -> Result<Ended> {
    use std::io::BufRead;
    let mut child = c.stdout(Stdio::piped()).spawn()?;
    started(child.id());
    let mut pipe = io::BufReader::new(child.stdout.take().ok_or_else(|| err("no pipe"))?);
    let (mut line, mut last) = (Vec::new(), Vec::new());
    let (mut unlogged, mut unshown) = (None, None);
    let read = loop {
        line.clear();
        match pipe.read_until(b'\n', &mut line) {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            Err(e) => break Err(e),
        }
        if unlogged.is_none() {
            unlogged = log.write_all(&line).err();
        }
        if unshown.is_none() {
            unshown = out.write_all(&line).err();
        }
        last.clone_from(&line);
    };
    drop(pipe);
    ended(child.id());
    let status = child.wait()?;
    read?;
    if let Some(e) = unlogged {
        return Err(err(format!("couldn't write its log: {e}")));
    }
    if let Some(e) = unshown {
        return Err(err(format!("couldn't write the step's output: {e}")));
    }
    Ok(Ended {
        code: exit_code(status),
        last: String::from_utf8_lossy(&last).trim_end().to_owned(),
    })
}
/// [`tee`], the command given `limit` seconds: past them it and every
/// process it started are stopped (`timeout` signals its whole process
/// group, and kills it a minute later if it's still there), and that's the
/// error, so a run that ran out never reads as one that said how it ended.
fn watch(c: Command, limit: u32, log: &mut dyn Write, out: &mut dyn Write) -> Result<Ended> {
    watch_duration(
        c,
        std::time::Duration::from_secs(u64::from(limit)),
        log,
        out,
    )
}

/// [`watch`] with a [`std::time::Duration`] budget so multi-stage runs can
/// enforce a single shared deadline without rounding sub-second remainders up
/// or passing `0` (which disables GNU `timeout`).
fn watch_duration(
    c: Command,
    limit: std::time::Duration,
    log: &mut dyn Write,
    out: &mut dyn Write,
) -> Result<Ended> {
    if limit < std::time::Duration::from_millis(1) {
        return Err(err(
            "it ran past its deadline before it could start: it can't tell",
        ));
    }
    let limit_arg = if limit.subsec_millis() == 0 {
        limit.as_secs().to_string()
    } else {
        format!("{:.3}", limit.as_secs_f64())
    };
    let mut bounded = cmd("timeout", &["--kill-after=60", &limit_arg]);
    bounded.arg(c.get_program()).args(c.get_args());
    for (k, v) in c.get_envs() {
        match v {
            Some(v) => bounded.env(k, v),
            None => bounded.env_remove(k),
        };
    }
    let started = std::time::Instant::now();
    let ended = tee(bounded, log, out)?;
    // 124 is `timeout`'s own; a kill after it is a signal's, once the
    // limit has passed.
    let ran_out = ended.code == 124 || (ended.code >= 128 && started.elapsed() >= limit);
    if ran_out {
        return Err(err(format!(
            "it ran past its {} minutes, so it was stopped before it could say: it can't tell",
            limit.as_secs() / 60
        )));
    }
    Ok(ended)
}
fn s(p: &Path) -> &str {
    p.to_str().expect("UTF-8 path")
}
/// Extracts the derivation map from `nix derivation show`'s JSON output,
/// supporting both the newer `{ derivations: { ... } }` envelope and the older
/// flat `{ "<drv>": { ... } }` form.
fn derivations_map(json: &[u8]) -> Result<serde_json::Map<String, serde_json::Value>> {
    let root: serde_json::Value = serde_json::from_slice(json)?;
    let map = root
        .get("derivations")
        .filter(|v| !v.is_null() && v.as_bool() != Some(false))
        .unwrap_or(&root)
        .as_object()
        .ok_or_else(|| err("derivations is not a JSON object"))?;
    Ok(map.clone())
}
fn nix_string(v: &str) -> String {
    // JSON is a Nix string too, after escaping interpolation's dollar.
    serde_json::to_string(v)
        .expect("string serializes to JSON")
        .replace('$', "\\$")
}
/// A build that prints nothing for this long has stopped making progress:
/// nix kills it (its `max-silent-time`) and the gate fails, rather than hold
/// its runner until the run's own limit ([`RUN_SECONDS`]) runs out (#1102). The rest of the
/// builds go on (`--keep-going`), and the leg still uploads what they
/// built. burrow's longest quiet stretch in a build that went on to pass
/// was 14 to 16 minutes, codex linking on a hosted runner.
const SILENT_SECONDS: u32 = 60 * 60;
/// How long a gate or negative run may take, its evaluations and builds
/// together: past it the worker and everything it started are stopped, and
/// the run can't tell (a gate's `error`, a negative with no result), with
/// why said, rather than hold its runner until the job is cut off with
/// nothing said (#1488). Every build is bounded on its own, but a run is
/// many of them, one after another, and its evaluations are bounded by
/// nothing else. The longest jobs that passed, in 40 to 200 of each caller's
/// (2026-11-23): a negative 112 minutes and a leg 87, burrow's on hosted
/// runners, and remi's fresh check 99; every other caller's 30 at most. So
/// this is the longest with room for a slower runner, and for a wait for a
/// heavy slot, which counts against it as the job's own did. flake-check.yml's
/// jobs each give their run this and what their other steps take
/// (burrow-flake-check's workflows `timeouts` test holds them to it).
const RUN_SECONDS: u32 = 180 * 60;
fn lines(v: &str) -> Vec<String> {
    v.lines().map(str::to_owned).collect()
}
fn nul(v: &[u8]) -> Result<Vec<String>> {
    v.split(|b| *b == 0)
        .filter(|x| !x.is_empty())
        .map(|x| Ok(String::from_utf8(x.to_vec())?))
        .collect()
}
fn root(drv: &str, to: &Path) -> Result<()> {
    checked(cmd(
        "nix-instantiate",
        &[
            "--add-root",
            s(to),
            "--argstr",
            "drv",
            drv,
            "--expr",
            "{ drv }: { type = \"derivation\"; name = \"root\"; outputName = \"out\"; drvPath = drv; }",
        ],
    ))?;
    Ok(())
}
struct Work(PathBuf);
impl Work {
    fn new(prefix: &str) -> Result<Self> {
        Self::new_in(&temp(), prefix)
    }
    fn new_in(base: &Path, prefix: &str) -> Result<Self> {
        Ok(Self(PathBuf::from(string(cmd(
            "mktemp",
            &["-d", s(&base.join(format!("{prefix}.XXXXXX")))],
        ))?)))
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        let _ = cmd("chmod", &["-R", "u+w", "--", s(&self.0)])
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn system() -> Result<String> {
    let v = string(cmd("nix", &["config", "show", "system"]))?;
    if v.is_empty()
        || !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(err(format!("can't evaluate for system {v}")));
    }
    Ok(v)
}
/// The nix config every build the worker starts reads: a caller's first,
/// then a build's silence limit, and, in a run that may write the build
/// store, what keeps a flake's own config out of it (builds.rs).
fn worker_config(caller: &str, writes: bool) -> String {
    let mut c = format!("{caller}\nmax-silent-time = {SILENT_SECONDS}");
    if writes {
        c.push('\n');
        c.push_str(builds::NIX_CONFIG);
    }
    c
}
fn run_subcommand(mode: &str, args: &[String]) -> Option<i32> {
    let status_bool = |label: &str, res: Result<bool>| match res {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            eprintln!("{label}: {e}");
            1
        }
    };
    let status_unit = |label: &str, res: Result<()>| match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{label}: {e}");
            1
        }
    };
    match mode {
        "plan" => Some(planner::cli_exit(args)),
        "shared" => Some(status_bool("shared", shared::shared_cli(args))),
        "leg" => Some(status_bool("leg", leg::cli(args))),
        "join" => Some(status_bool("join", join_cli::cli(args))),
        "run" => Some(status_bool("run", single::cli(args))),
        "summary" => Some(status_unit("summary", result::summary_cli(args))),
        "predicate" => Some(status_unit("predicate", attest::predicate_cli(args))),
        _ => None,
    }
}

fn run_worker(args: &[String]) -> i32 {
    let kind = args.first().map(String::as_str);
    if kind == Some("leg") {
        return leg::worker_cli(&args[1..]);
    }
    if kind == Some("shared") {
        return leg::shared_worker_cli(&args[1..]);
    }
    builds::announce_bootstrap_drop();
    let result = match kind {
        Some("negative") => negative::negative(),
        _ => Err(err("expected negative, leg, or shared")),
    };
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn main() {
    let mode = env::args().nth(1).unwrap_or_default();
    // A child performs the work so its stdout and stderr share one pipe, as
    // tee did; the parent preserves its exit status and writes the attested log.
    if mode == "--build" {
        let args: Vec<_> = env::args().skip(2).collect();
        let result = build::checks(None, &args[1..], Path::new(&args[0]));
        // 1 for a failure said, the gate's BROKEN for a build stopped before
        // it could say (negative.rs's `alone_of`).
        std::process::exit(verdict::worker(result));
    }
    // gate-reuse's lookup, before anything is built; its answer goes to
    // the step's outputs.
    if mode == "reuse" {
        match reuse::reuse() {
            Ok(true) => return,
            Ok(false) => std::process::exit(1),
            Err(e) => {
                eprintln!("gate-reuse: can't tell ({e}), so the gate runs");
                std::process::exit(1);
            }
        }
    }
    let rest: Vec<String> = env::args().skip(2).collect();
    if let Some(code) = run_subcommand(&mode, &rest) {
        std::process::exit(code);
    }
    if mode == "--worker" {
        std::process::exit(run_worker(&rest));
    }
    if mode != "negative" {
        eprintln!("expected negative, reuse, plan, shared, leg, join, run, summary, or predicate");
        std::process::exit(1);
    }
    let watched = (|| -> Result<Ended> {
        let path = temp().join("negative.log");
        let mut log = fs::File::create(&path)
            .map_err(|e| err(format!("couldn't create {}: {e}", path.display())))?;
        let mut c = merged(s(&env::current_exe()?), &["--worker", "negative"]);
        // Every build the worker starts, its own and the nix and heavy
        // processes it runs, reads this; a caller's settings come first.
        c.env(
            "NIX_CONFIG",
            worker_config(&var("NIX_CONFIG"), builds::writes()),
        );
        watch(c, RUN_SECONDS, &mut log, &mut io::stdout())
    })();
    match watched {
        Ok(ended) => std::process::exit(ended.code),
        Err(e) => {
            // What it found has no whole log to be signed over: it can't tell.
            let _ = fs::remove_file(temp().join("negative.json"));
            let _ = writeln!(
                io::stdout(),
                "::error title=The negative run couldn't tell::{}",
                e.to_string().replace('%', "%25")
            );
            std::process::exit(1);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    /// A sink with no room (ENOSPC is 28).
    struct Full;
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(28))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn three_lines() -> Command {
        cmd("sh", &["-c", "echo one; echo two; echo three; exit 1"])
    }
    #[test]
    fn a_full_log_is_the_error_once_the_command_has_said_all() {
        let mut out = Vec::new();
        let Err(e) = tee(three_lines(), &mut Full, &mut out) else {
            panic!("a full log passed");
        };
        assert!(e.to_string().contains("No space left on device"), "{e}");
        assert!(!e.is::<verdict::Failed>());
        assert_eq!(out, b"one\ntwo\nthree\n");
    }
    #[test]
    fn a_full_step_output_is_the_error_and_the_log_is_whole() {
        let mut log = Vec::new();
        let Err(e) = tee(three_lines(), &mut log, &mut Full) else {
            panic!("a full output passed");
        };
        assert!(e.to_string().contains("No space left on device"), "{e}");
        assert_eq!(log, b"one\ntwo\nthree\n");
    }
    /// A run past its limit is stopped, with what it started: here a
    /// grandchild that holds the pipe open, as a build's nix does, so
    /// stopping the worker alone would never end the read.
    #[test]
    fn a_run_past_its_limit_is_stopped_whole_and_cant_tell() {
        let started = std::time::Instant::now();
        let mut out = Vec::new();
        let c = cmd("sh", &["-c", "echo started; sleep 600 & sleep 600"]);
        let Err(e) = watch(c, 1, &mut Vec::new(), &mut out) else {
            panic!("a run past its limit said how it ended");
        };
        assert!(e.to_string().contains("ran past its 0 minutes"), "{e}");
        assert!(!e.is::<verdict::Failed>());
        assert_eq!(out, b"started\n");
        assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());
    }
    #[test]
    fn a_run_inside_its_limit_ends_as_it_said() {
        let ended = watch(three_lines(), 60, &mut Vec::new(), &mut Vec::new()).unwrap();
        assert_eq!((ended.code, ended.last.as_str()), (1, "three"));
    }
    #[test]
    fn only_a_failure_said_is_a_checks() {
        let _broke = verdict::BROKE_HELD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(verdict::worker(Ok(false)), 1);
        assert_eq!(verdict::worker(Err(failed("refused"))), 1);
        assert_eq!(verdict::worker(Err(err("tar failed"))), verdict::BROKEN);
        let full = io::Error::from_raw_os_error(28);
        assert_eq!(verdict::worker(Err(full.into())), verdict::BROKEN);
        assert!(!run(cmd("sh", &["-c", "exit 100"])).unwrap());
        assert!(!run(cmd("sh", &["-c", "kill -9 $$"])).unwrap());
        // Stopped, so the failure that followed isn't a check's.
        assert_eq!(verdict::worker(Ok(false)), verdict::BROKEN);
    }
}
