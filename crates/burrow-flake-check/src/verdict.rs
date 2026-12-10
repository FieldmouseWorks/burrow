//! What a gate that didn't pass signs (#1400): `fail` takes someone saying a
//! check, or the flake, failed; whatever else ended it is the gate's own
//! `error`, with why. That way round, as a gate with no room to write, or
//! killed, can't be counted on to say it broke.
use super::*;
/// The worker's exit when the gate broke; 1 is a check's failure alone.
pub const BROKEN: i32 = 3;
/// From here up an exit says a command was killed or never ran (126, 127,
/// 128 and a signal), so nothing of what it was checking.
pub const STOPPED: i32 = 126;
/// Why a command that judges the flake said nothing of it, from its exit:
/// killed or never run (from [`STOPPED`] up), or, as heavy, stopped at its
/// slot's ceiling ([`burrow_heavy::TIMED_OUT`]), couldn't read its arguments
/// ([`burrow_heavy::USAGE`]), or couldn't get a slot ([`burrow_heavy::BUSY`]);
/// none when it said.
pub fn stopped(program: &str, code: i32) -> Option<String> {
    if code >= STOPPED {
        Some(format!(
            "{program} was killed or couldn't run (exit {code})"
        ))
    } else if program == "heavy" {
        if code == i32::from(burrow_heavy::TIMED_OUT) {
            Some(format!(
                "heavy stopped it at its slot's time limit (exit {code})"
            ))
        } else if code == i32::from(burrow_heavy::USAGE) {
            Some(format!("heavy couldn't read its arguments (exit {code})"))
        } else if code == i32::from(burrow_heavy::BUSY) {
            Some(format!("heavy couldn't get a slot (exit {code})"))
        } else {
            None
        }
    } else {
        None
    }
}
/// The flake's own failure, or what the gate refuses of it or of how it was
/// called: the same on a second try. Every other error is the gate's.
#[derive(Debug)]
pub struct Failed(String);
impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Failed {}
pub fn failed(s: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(Failed(s.into()))
}
/// The first way the gate broke in a step it went on from (the other
/// builds, the whole-flake fallback): what a failure after it is.
static BROKE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// How many times it has broken, so a step can tell it broke in its own
/// span ([`breaks`]).
static BREAKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Held by a test that has the gate break or reads how it ended, since
/// [`BROKE`] is the process's.
#[cfg(test)]
pub static BROKE_HELD: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub fn broke(e: &(dyn std::error::Error + Send + Sync)) {
    BREAKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Ok(mut first) = BROKE.lock() {
        first.get_or_insert_with(|| e.to_string());
    }
}
/// How many times the gate has broken: one more after a step than before
/// it, and that step was stopped before it could say.
pub fn breaks() -> usize {
    BREAKS.load(std::sync::atomic::Ordering::SeqCst)
}
/// How a command that judges the flake ended: whether it passed, or an
/// error if it was stopped before it could say.
pub fn passed(program: &str, status: std::process::ExitStatus) -> Result<bool> {
    let code = exit_code(status);
    match stopped(program, code) {
        Some(why) => Err(err(why)),
        None => Ok(code == 0),
    }
}
/// [`checked`], for a command whose failure is the flake's.
pub fn judged(c: Command) -> Result<Vec<u8>> {
    let program = program(&c);
    let o = output(c)?;
    if o.status.success() {
        return Ok(o.stdout);
    }
    io::stderr().write_all(&o.stderr)?;
    passed(&program, o.status)?;
    Err(failed(format!("{program} failed: {}", o.status)))
}
/// The gate worker's exit, its error said as its last line: the parent's
/// reason when it broke.
pub fn worker(result: Result<bool>) -> i32 {
    let mut own = None;
    match result {
        Ok(true) => return 0,
        Ok(false) => {}
        Err(e) if e.is::<Failed>() => eprintln!("{e}"),
        Err(e) => own = Some(e.to_string()),
    }
    let first = BROKE.lock().ok().and_then(|mut first| first.take());
    match first.or(own) {
        Some(why) => {
            eprintln!("{}", one_line(&why));
            BROKEN
        }
        None => 1,
    }
}
pub fn note(why: &str) {
    eprintln!("::error title=The gate broke::{}", one_line(why));
}
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
