//! What starts a policy pass, and what lets one end early (burrow#1693, I4).
//!
//! No clock runs the policy. A pass starts from an event: a change to the
//! settings ([`burrow_settings::Config::reconcile_wake`]) or to the level,
//! a job's wake ([`crate::policy::wake`]: a park, a turn's end, an unstick,
//! a turn that finds itself denied), boot and each switch, the scope's
//! expiry ([`arm_expiry`]), and a pass that left work it couldn't finish
//! ([`retry`]). Each wake is a file the pass removes before it reads what
//! the wake says changed, and its unit watches with `PathExists=`, so one
//! raised as a pass ends starts the next rather than being dropped on a
//! unit still running.
//!
//! A pass woken by none of them, with nothing it reads changed since the
//! last one that finished everything ([`idle`]), returns before it looks
//! at any job, and at systemd only during a scope, to book its end again
//! if the user's manager lost it ([`arm_expiry`]).
use crate::{config::Config, now, read, swap, systemd};
use std::fs;
use std::io;
use std::path::PathBuf;

const JOB_WAKE: &str = ".policy-wake";
const SETTLED: &str = ".policy-settled";
const EXPIRY: &str = ".policy-expiry";
const RETRY: &str = ".policy-retry";

/// How long a pass that left work waits to try again, the first time; each
/// time after that it's left work again, twice as long, up to [`RETRY_MOST`].
const RETRY_AFTER: i64 = 30;
const RETRY_MOST: i64 = 30 * 60;

/// The files that wake a pass: the jobs' own, and the settings'.
fn wakes(cfg: &Config) -> Vec<PathBuf> {
    let mut wakes = vec![cfg.jobs.join(JOB_WAKE)];
    if let Some(settings) = &cfg.settings {
        wakes.push(settings.reconcile_wake());
    }
    wakes
}

/// Raise the jobs' wake, for [`crate::policy::wake`].
pub(crate) fn raise(cfg: &Config) -> io::Result<()> {
    swap(&cfg.jobs.join(JOB_WAKE), &crate::now_nanos().to_string())
}

/// Take every wake that's up, before the pass reads anything: whether one
/// was. One raised from here on is either seen by this pass's last look
/// ([`raised`]) or left to start the next.
pub(crate) fn take(cfg: &Config) -> bool {
    let mut woken = false;
    for wake in wakes(cfg) {
        match fs::remove_file(&wake) {
            Ok(()) => woken = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            // Can't take it: say woken, and let the pass find out why.
            Err(e) => {
                eprintln!(
                    "proj: couldn't take the policy wake {}: {e}",
                    wake.display()
                );
                woken = true;
            }
        }
    }
    woken
}

/// Whether a wake was raised since [`take`].
pub(crate) fn raised(cfg: &Config) -> bool {
    wakes(cfg).iter().any(|w| w.exists())
}

/// What a finished pass read, all of it: the policy (`generation`), the
/// tracked settings, this boot (units die on a reboot whatever the policy
/// says) and this proj (a new one may judge differently).
fn fingerprint(cfg: &Config, generation: &impl std::hash::Hash) -> Result<String, String> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    generation.hash(&mut h);
    if let Some(settings) = &cfg.settings {
        serde_json::to_string(settings)
            .map_err(|e| e.to_string())?
            .hash(&mut h);
    }
    read(std::path::Path::new("/proc/sys/kernel/random/boot_id")).hash(&mut h);
    cfg.me.hash(&mut h);
    Ok(format!("{:016x}", h.finish()))
}

/// Whether nothing the last finished pass read has changed: then this one
/// has nothing to do.
pub(crate) fn idle(cfg: &Config, generation: &impl std::hash::Hash) -> Result<bool, String> {
    Ok(read(&cfg.jobs.join(SETTLED)) == Some(fingerprint(cfg, generation)?))
}

/// A pass is under way: until it finishes everything, no later one is idle.
pub(crate) fn unsettle(cfg: &Config) -> Result<(), String> {
    match fs::remove_file(cfg.jobs.join(SETTLED)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// A pass finished everything with `generation` in force.
pub(crate) fn settled(cfg: &Config, generation: &impl std::hash::Hash) -> Result<(), String> {
    let _ = fs::remove_file(cfg.jobs.join(RETRY));
    swap(&cfg.jobs.join(SETTLED), &fingerprint(cfg, generation)?).map_err(|e| e.to_string())
}

/// A one-shot in the user's manager in `secs`, as `unit`, that wakes the
/// policy (`proj _policy_wake`): its pass then runs in the policy's own unit,
/// retried with its backoff should it fail, and never lost to a pass already
/// under way, which the wake's file outlives.
fn book(cfg: &Config, unit: &str, secs: i64) -> bool {
    systemd::systemd_run(cfg)
        .args(["--quiet", "--collect"])
        .arg(format!("--unit={unit}"))
        .arg(format!("--on-active={}s", secs.max(1)))
        .arg("--timer-property=AccuracySec=1s")
        .arg(&cfg.me)
        .arg("_policy_wake")
        .status()
        .is_ok_and(|s| s.success())
}

/// What a marker file says of its one-shot (`AT UNIT [TRIES]`): when for,
/// and how many times running, if it's still booked.
fn booked(cfg: &Config, marker: &str) -> Option<(String, u32)> {
    let text = read(&cfg.jobs.join(marker))?;
    let mut words = text.split(' ');
    let (when, unit) = (words.next()?, words.next()?);
    let tries = words.next().and_then(|t| t.parse().ok()).unwrap_or(0);
    systemd::active(cfg, &format!("{unit}.timer")).then(|| (when.to_owned(), tries))
}

/// How many retries in a row a marker file says were booked, booked or not.
fn tries(cfg: &Config, marker: &str) -> u32 {
    read(&cfg.jobs.join(marker))
        .and_then(|t| t.split(' ').nth(2).and_then(|t| t.parse().ok()))
        .unwrap_or(0)
}

/// The scope's end wakes a pass, as soon as it's over and never before.
/// Its one-shot doesn't outlive a reboot or the user's manager, so it's
/// booked again whenever none is.
pub(crate) fn arm_expiry(cfg: &Config) -> Result<(), String> {
    let Some(until) = cfg
        .settings
        .as_ref()
        .and_then(|s| s.scope_until().ok().flatten())
    else {
        return Ok(());
    };
    if booked(cfg, EXPIRY).is_some_and(|(when, _)| when == until.to_string()) {
        return Ok(());
    }
    let at = now();
    let unit = format!("proj-policy-expiry-{until}-{at}");
    // Its end second has passed by the time it fires: AccuracySec only
    // delays.
    if !book(cfg, &unit, until - at + 1) {
        return Err("could not schedule policy expiry".into());
    }
    swap(&cfg.jobs.join(EXPIRY), &format!("{until} {unit}")).map_err(|e| e.to_string())
}

/// A pass left work it can't finish now and no event will say when it can
/// (a job's lock held, the watchdog's waits not written): try again in a
/// while, once, while none is booked, backing off while each try leaves
/// work again, so what stays stuck doesn't become a clock of its own. A pass
/// that finishes everything starts the count again ([`settled`]).
///
/// One that can't be booked fails the pass, whose unit's restart then comes
/// back for the work instead: nothing else would.
pub(crate) fn retry(cfg: &Config) -> Result<(), String> {
    if booked(cfg, RETRY).is_some() {
        return Ok(());
    }
    let tries = tries(cfg, RETRY);
    let after = (RETRY_AFTER << tries.min(10)).min(RETRY_MOST);
    let at = now();
    let unit = format!("proj-policy-retry-{at}");
    if !book(cfg, &unit, after) {
        return Err("could not schedule the policy's retry".into());
    }
    // Booked: it fires whether or not its note is kept, and a lost note
    // costs at most one retry more.
    if let Err(e) = swap(&cfg.jobs.join(RETRY), &format!("{at} {unit} {}", tries + 1)) {
        eprintln!("proj: couldn't note the policy's retry: {e}");
    }
    Ok(())
}
