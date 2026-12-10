//! A held stall's condition is read within bounds, each read and all of a
//! run's together: a gh, systemctl or nixos-version that hangs is unread,
//! which holds, so a pass still saves what it found and sends a hold whose
//! deadline has come up the ladder, inside the service's TimeoutStartSec.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use burrow_watchdog::MIN;
use burrow_watchdog::hold::{Condition, Hold, wait};
use burrow_watchdog::ladder::run;
use burrow_watchdog::world::{Readers, Real, World};
use common::{Fake, H, Machine, T, item};
use serde_json::json;

/// What one read gets here: far less than a hanging reader takes.
const READ: Duration = Duration::from_millis(500);
/// Past every bound these tests give, and well short of the one before.
const SOON: Duration = Duration::from_secs(3);

/// Every reader `program`, each read given `read_for`, the run `reads_for`.
fn readers(program: &Path, read_for: Duration, reads_for: Duration) -> Readers {
    Readers {
        gh: program.into(),
        systemctl: program.into(),
        journalctl: program.into(),
        nixos_version: program.into(),
        read_for,
        reads_for,
    }
}

/// A reader that hangs (GitHub not answering, systemd stuck) for longer than
/// any bound here.
fn hanging(dir: &Path) -> PathBuf {
    let hang = dir.join("hang");
    burrow_test::executable(&hang, "#!/bin/sh\nsleep 5\n");
    hang
}

fn condition(words: &[&str]) -> Condition {
    Condition::parse(&[words, &["w"]].concat()).unwrap().0
}

// Whatever it's on, a read that hangs is unread once its time is up.
#[test]
fn a_read_that_hangs_is_unread_within_its_bound() {
    let m = Machine::new();
    let world = Real::with(
        &m.cfg,
        readers(&hanging(m._dir.path()), READ, Duration::from_secs(30)),
    );
    for words in [
        &["pr", "sam/r#9", "open"][..],
        &["label", "sam/r#9", "hold"],
        &["unit", "box-build.service", "active"],
        &["deployed", "abc1234"],
    ] {
        let at = Instant::now();
        assert_eq!(world.reading(&condition(words)), None, "{words:?}");
        assert!(at.elapsed() < SOON, "{words:?}: {:?}", at.elapsed());
    }
}

// A run's reads together take no longer than its time for them, however many
// holds it has; once that's spent, nothing more is asked at all.
#[test]
fn a_runs_reads_end_with_its_time_for_them() {
    let m = Machine::new();
    let world = Real::with(
        &m.cfg,
        readers(&hanging(m._dir.path()), READ, Duration::from_secs(1)),
    );
    let at = Instant::now();
    for n in 0..6 {
        let on = condition(&["pr", &format!("sam/r#{}", n + 1), "open"]);
        assert_eq!(world.reading(&on), None, "{n}");
    }
    assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());

    let ran = m._dir.path().join("ran");
    let gh = m._dir.path().join("gh");
    burrow_test::executable(
        &gh,
        format!(
            "#!/bin/sh\ntouch '{}'\nprintf 'HTTP/2.0 200 OK\\n\\n{{\"state\":\"open\"}}'\n",
            ran.display()
        ),
    );
    let on = condition(&["pr", "sam/r#9", "open"]);
    let spent = Real::with(&m.cfg, readers(&gh, READ, Duration::ZERO));
    assert_eq!(spent.reading(&on), None);
    assert!(!ran.exists());
    let fresh = Real::with(&m.cfg, readers(&gh, SOON, SOON));
    assert_eq!(fresh.reading(&on).as_deref(), Some("open"));
    assert!(ran.exists());
}

/// The machine's reads, and everything else the test machine's.
struct Reads<'a> {
    fake: &'a Fake,
    real: Real<'a>,
}

impl World for Reads<'_> {
    fn proj(&self, args: &[&str]) -> (bool, String) {
        self.fake.proj(args)
    }
    fn kick(&self, path: &str) {
        self.fake.kick(path);
    }
    fn notify(&self, args: &[&str]) -> Option<i32> {
        self.fake.notify(args)
    }
    fn reading(&self, on: &Condition) -> Option<String> {
        self.real.reading(on)
    }
}

// A pass at a hold's deadline with GitHub hanging: its read is unread in its
// time, so the stuck issue hears and the pass saves that, rather than
// systemd stopping it mid-read with nothing saved.
#[test]
fn a_pass_with_github_hanging_still_sends_a_hold_up_at_its_deadline() {
    let m = Machine::new();
    let items = json!({"sam/r#7": item(T - 3.0 * H, T - MIN, None)});
    m.write(&m.steward, items.clone(), T);
    m.run(T);
    m.reads("sam/r#9 is open", "open");
    let hold = Hold::new(
        condition(&["pr", "sam/r#9", "open"]),
        60,
        "it lands first",
        T + MIN,
    );
    wait(&m.cfg, &m.world, "autoland", "sam/r#7", &hold).unwrap();
    m.state_of("job-1", "done");
    let world = Reads {
        fake: &m.world,
        real: Real::with(
            &m.cfg,
            readers(&hanging(m._dir.path()), READ, Duration::from_secs(30)),
        ),
    };
    let now = hold.until + MIN;
    m.write(&m.steward, items, now);
    let at = Instant::now();
    run(&m.cfg, &world, now).unwrap();
    assert!(at.elapsed() < SOON, "{:?}", at.elapsed());
    assert_eq!((m.runs().len(), m.escalated().len()), (1, 1));
    assert!(m.state().stalls.values().all(|st| st.hold.is_none()));
}
