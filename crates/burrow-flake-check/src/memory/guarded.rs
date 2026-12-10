//! Single memory-heavy command execution under reservation admission and
//! runtime watch.
use super::{Gauge, POLL, note};
use crate::reserve::{Pool, RESERVE, machine_pool};
use crate::{Command, Output, Result, Stdio, err, io};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Run a single memory-heavy command under reservation admission and a runtime
/// watch (`room() < floor` stops it), so a bulk evaluation never starves the
/// machine before falling back. `key` isolates learned peaks per batch size
/// (e.g. `whole-16`, `whole-8`, `whole-4`, `whole-2`).
pub fn guarded_with_key(c: Command, what: &str, key: &str) -> Result<Output> {
    let gauge = Gauge::machine();
    let pool = machine_pool(key);
    guarded_within_pool(&gauge, &pool, c, what)
}
#[cfg(test)]
pub(super) fn guarded_within(gauge: &Gauge, c: Command, what: &str) -> Result<Output> {
    let pool = Pool::ephemeral("test:whole".into());
    guarded_within_pool(gauge, &pool, c, what)
}
pub(super) fn guarded_within_pool(
    gauge: &Gauge,
    pool: &Pool,
    mut c: Command,
    what: &str,
) -> Result<Output> {
    use std::sync::{
        Condvar,
        atomic::{AtomicBool, Ordering},
    };
    struct Done<'a>(&'a (Mutex<bool>, Condvar));
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }
    let lease = Arc::new(
        pool.try_acquire_guarded(
            || (gauge.room)().map_err(|e| e.to_string()),
            gauge.floor,
            what,
        )
        .map_err(err)?,
    );
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let pid = child.id();
    let (mut out, mut errs) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let child = Arc::new(Mutex::new(child));
    let done = (Mutex::new(false), Condvar::new());
    let stopped = AtomicBool::new(false);
    let peak = Arc::new(Mutex::new((gauge.held)(pid)));
    let read = |r: &mut dyn io::Read| {
        let mut v = Vec::new();
        r.read_to_end(&mut v).map(|_| v)
    };
    let (stdout, stderr, status) = std::thread::scope(|s| -> Result<_> {
        let _finish = Done(&done);
        let e = s.spawn(|| read(&mut errs));
        let lease_ref = &lease;
        let peak_ref = &peak;
        s.spawn(|| {
            let mut guard = done.0.lock().unwrap();
            loop {
                let (g, _) = done.1.wait_timeout_while(guard, POLL, |d| !*d).unwrap();
                if *g {
                    break;
                }
                drop(g);
                let h = (gauge.held)(pid);
                {
                    let mut p = peak_ref.lock().unwrap();
                    *p = (*p).max(h);
                }
                lease_ref.update_actual(h);
                if let Ok(r) = (gauge.room)()
                    && r < gauge.floor
                {
                    if child.lock().unwrap().kill().is_ok() {
                        stopped.store(true, Ordering::SeqCst);
                        note(format_args!(
                            "{}G free, under {}G: stopped {what}",
                            r >> 30,
                            gauge.floor >> 30
                        ));
                    }
                    break;
                }
                guard = done.0.lock().unwrap();
            }
        });
        let stdout = read(&mut out);
        let stderr = e.join().unwrap();
        let status = loop {
            if let Some(status) = child.lock().unwrap().try_wait()? {
                break status;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        Ok((stdout, stderr, status))
    })?;
    let observed_peak = *peak.lock().unwrap();
    if stopped.load(Ordering::SeqCst) {
        if observed_peak > RESERVE {
            lease.record_peak(observed_peak);
        }
        return Err(err(format!(
            "{what} was stopped: the job ran short of memory"
        )));
    }
    lease.record_peak(observed_peak);
    Ok(Output {
        status,
        stdout: stdout?,
        stderr: stderr?,
    })
}
