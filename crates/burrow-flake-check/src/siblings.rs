//! What the negative's builds of checks on their own have running, so a
//! catch once confirmed stops the rest of them (#1730): with the new tests
//! seen failing on the old code, nothing another build finds changes what
//! the run says, and a VM test still going can hold the runner for half an
//! hour. A process is stopped with everything it started, as
//! `burrow_process::kill_tree` stops it, never the run's own process group,
//! which `RUN_SECONDS`' `timeout` signals whole.
use super::*;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

#[derive(Default)]
pub(super) struct Siblings {
    running: Mutex<Vec<u32>>,
    stopped: AtomicBool,
}

impl Siblings {
    /// [`tee`], its process and all it started stopped if [`Self::stop`]
    /// is called while it runs, or was before it started.
    pub(super) fn tee(
        &self,
        c: Command,
        log: &mut dyn Write,
        out: &mut dyn Write,
    ) -> Result<Ended> {
        tee_with(
            c,
            log,
            out,
            &|pid| {
                let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
                running.push(pid);
                // Looked at with the list held, as stop takes it: a
                // process started as it stops is stopped by one or other.
                if self.stopped.load(Ordering::SeqCst) {
                    burrow_process::kill_tree(pid);
                }
            },
            &|pid| {
                self.running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|p| *p != pid);
            },
        )
    }

    /// Stops everything running, and whatever starts after.
    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if !running.is_empty() {
            println!(
                "the new tests are caught failing on the old code: stopping the {} builds still running, which can't change that",
                running.len()
            );
        }
        for &pid in running.iter() {
            burrow_process::kill_tree(pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A build running when the catch is confirmed is stopped, with what it
    /// started: here a process of its own that holds the pipe open, as a
    /// build's nix does, so stopping the build alone would never end the
    /// read. One that starts after is stopped at once.
    #[test]
    fn a_stop_ends_what_runs_and_what_starts_after() {
        let siblings = Siblings::default();
        let started = Instant::now();
        let long = || cmd("sh", &["-c", "echo started; sleep 60 & sleep 60"]);
        std::thread::scope(|scope| {
            let running = scope.spawn(|| siblings.tee(long(), &mut io::sink(), &mut io::sink()));
            while siblings.running.lock().unwrap().is_empty() {
                std::thread::sleep(Duration::from_millis(10));
            }
            siblings.stop();
            let ended = running.join().unwrap().unwrap();
            assert_ne!(ended.code, 0);
        });
        let after = siblings
            .tee(long(), &mut io::sink(), &mut io::sink())
            .unwrap();
        assert_ne!(after.code, 0);
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{:?}",
            started.elapsed()
        );
        assert!(siblings.running.lock().unwrap().is_empty());
    }

    /// Without a stop, what runs is left alone and says how it ended.
    #[test]
    fn without_a_stop_a_build_ends_as_it_said() {
        let siblings = Siblings::default();
        let mut log = Vec::new();
        let ended = siblings
            .tee(
                cmd("sh", &["-c", "echo one; exit 3"]),
                &mut log,
                &mut io::sink(),
            )
            .unwrap();
        assert_eq!((ended.code, log.as_slice()), (3, b"one\n".as_slice()));
        assert!(siblings.running.lock().unwrap().is_empty());
    }
}
