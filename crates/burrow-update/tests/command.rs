//! HOST-update as the machine runs it: burrow-update CONFIG [--force |
//! status], and the word a VM test's heavy slot runs (vm-test), with stand-ins for what it runs as root that keep how they were
//! run in FAKE, a dir of the test's own. A run's own steps are the
//! library's tests (run_tests.rs); these are its words, what it says, and
//! its exits.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

fn program() -> &'static str {
    burrow_test::program!("burrow-update")
}

/// Shared stand-ins, installed by burrow_test and cached for the test binary.
fn bin() -> &'static Path {
    static BIN: OnceLock<tempfile::TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin = tempfile::tempdir().unwrap();
        for (name, text) in [
            (
                "sudo",
                // Never inside itself: a run it starts that starts it again
                // would never end.
                "#!/bin/sh\n[ -z \"$IN_SUDO\" ] || exit 9\necho \"$*\" >>\"$FAKE/sudo\"\n[ \"$1\" = -- ] || exit 9\nshift\nexport IN_SUDO=1\nexec \"$@\"\n",
            ),
            (
                "systemctl",
                "#!/bin/sh\necho \"$*\" >>\"$FAKE/systemctl\"\nprintf 'NEXT LEFT UNIT\\nSun 10:00 5min burrow-events-catch-up.timer\\n\\n1 timers listed.\\n'\n",
            ),
            (
                "install",
                "#!/bin/sh\necho \"$*\" >>\"$FAKE/install\"\necho \"install: cannot change owner\" >&2\nexit 1\n",
            ),
        ]
        .into_iter()
        .chain(OTHERS.iter().map(|&name| {
            (
                name,
                "#!/bin/sh\necho \"${0##*/} $*\" >>\"$FAKE/others\"\n",
            )
        })) {
            let path = bin.path().join(name);
            burrow_test::executable(&path, text);
        }
        // For a run as nobody, too.
        burrow_test::permissions(bin.path(), 0o755);
        bin
    })
    .path()
}

/// What these tests never get as far as running: each only says it ran.
const OTHERS: [&str; 8] = [
    "runuser",
    "box-switch",
    "box-confirm",
    "box-health",
    "box-notify",
    "vulnix",
    "curl",
    "systemd-cat",
];

fn root() -> bool {
    rustix::process::geteuid().is_root()
}

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    /// A machine with nothing run yet: no clone, no state.
    fn new() -> Machine {
        let m = Machine {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::create_dir(m.path("fake")).unwrap();
        if root() {
            // For nobody (`command`), who may write where it keeps its
            // state and the stand-ins keep what they did.
            for p in ["", "fake"] {
                burrow_test::permissions(m.path(p), 0o777);
            }
        }
        let b = bin();
        let config = serde_json::json!({
            "update": "box-update", "host": "box", "state": m.path("state"), "work": m.path("scratch/work"),
            "user": "sam", "home": m.path("home"), "uid": 1000, "runuser": b.join("runuser"), "path": "/b",
            "configuration": "box", "system": "x86_64-linux", "heavy": null,
            "program": program(), "project": "homelab", "app": null, "train": null,
            "origin": "https://github.com/sam/homelab", "flake": m.path("operator"),
            "group": "users", "owner": "Sam", "manifest": null,
            "releases": "https://downloads.example/claude", "checks": ["vm"],
            "within": "15min", "switchState": m.path("switch"), "currentSystem": m.path("current-system"),
            "lock": m.path("update.lock"), "timers": ["burrow-events-catch-up.timer"],
            "wake": m.path("state/update-wake.json"),
            "tools": {"sudo": b.join("sudo"), "switch": b.join("box-switch"),
                      "confirm": b.join("box-confirm"), "boot": null, "health": b.join("box-health"),
                      "notify": b.join("box-notify"), "vulnix": b.join("vulnix"), "curl": b.join("curl"),
                      "install": b.join("install"), "logger": b.join("systemd-cat"),
                      "systemctl": b.join("systemctl")},
        });
        fs::write(m.path("config.json"), config.to_string()).unwrap();
        m
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    /// HOST-update with `words`, as anyone but root starts it, so it goes
    /// through sudo wherever the tests run: as nobody, when they run as
    /// root.
    fn command(&self, words: &[&str]) -> Command {
        let mut c = burrow_test::command(program());
        c.arg(self.path("config.json"))
            .args(words)
            .env("FAKE", self.path("fake"));
        if root() {
            c.uid(65534).gid(65534);
        }
        c
    }

    fn run(&self, words: &[&str]) -> Output {
        self.command(words).output().unwrap()
    }

    /// How the stand-in `name` was run.
    fn fake(&self, name: &str) -> String {
        fs::read_to_string(self.path("fake").join(name)).unwrap_or_default()
    }
}

fn said(out: &Output) -> (Option<i32>, String, String) {
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_work_limit_it_cant_read_exits_2_rather_than_running_with_none() {
    let m = Machine::new();
    for limit in ["4h", "0", "-1", ""] {
        let out = m
            .command(&[])
            .env("IN_SUDO", "1")
            .env("BURROW_UPDATE_WORK_LIMIT", limit)
            .arg("__through-sudo")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{limit}: {out:?}");
        assert!(
            said(&out).2.contains("not seconds to work in"),
            "{limit}: {out:?}"
        );
    }
}

#[test]
fn a_usage_or_a_config_it_cant_take_exits_2_having_run_nothing() {
    let m = Machine::new();
    let out = burrow_test::command(program()).output().unwrap();
    assert_eq!(
        said(&out),
        (
            Some(2),
            String::new(),
            "usage: burrow-update CONFIG [--force | status]\n".into()
        )
    );
    let out = burrow_test::command(program())
        .arg(m.path("none.json"))
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(said(&out).2.starts_with("burrow-update: "));
    for words in [
        &["go"][..],
        &["status", "--force"],
        &["--force", "--force"],
        &["__through-sudo", "go"],
        &["-f"],
    ] {
        assert_eq!(
            said(&m.run(words)),
            (
                Some(2),
                String::new(),
                "usage: box-update [--force | status]\n".into()
            ),
            "{words:?}"
        );
    }
    assert_eq!(m.fake("sudo"), "");
    assert!(!m.path("state").exists());
    // The VM tests a run is told to run instead go into flake references
    // as well.
    let out = m
        .command(&[])
        .env("BURROW_UPDATE_CHECKS", "vm ../x")
        .output()
        .unwrap();
    assert_eq!(
        said(&out),
        (
            Some(2),
            String::new(),
            "box-update: ../x: not a VM test's name\n".into()
        )
    );
    assert_eq!(m.fake("install"), "", "nothing run");
}

#[test]
fn status_goes_through_sudo_for_anyone_else() {
    let m = Machine::new();
    let out = m.run(&["status"]);
    assert_eq!(
        said(&out),
        (
            Some(0),
            "no run yet\nSun 10:00 5min burrow-events-catch-up.timer\n\n".into(),
            String::new()
        )
    );
    assert_eq!(
        m.fake("sudo"),
        format!(
            "-- {program} {} __through-sudo status\n",
            m.path("config.json").display(),
            program = program()
        )
    );
    assert_eq!(
        m.fake("systemctl"),
        "list-timers burrow-events-catch-up.timer --no-pager\n"
    );
}

#[test]
fn a_run_says_what_it_did_and_why_it_broke() {
    let m = Machine::new();
    // A switch someone has pending: held, said and kept.
    fs::create_dir(m.path("switch")).unwrap();
    fs::write(m.path("switch/pending"), "").unwrap();
    for words in [&[][..], &["--force"]] {
        let out = m.run(words);
        assert_eq!(
            said(&out),
            (
                Some(0),
                "a box-switch is pending; trying again next run\n".into(),
                String::new()
            ),
            "{words:?}"
        );
        let status: serde_json::Value =
            serde_json::from_slice(&fs::read(m.path("state/status.json")).unwrap()).unwrap();
        assert_eq!(status["result"], "held");
    }
    assert!(m.path("state/jobs").is_dir() && m.path("state/logs").is_dir());
    // Its clone not made: it broke, said on stderr, and nothing kept.
    fs::remove_file(m.path("switch/pending")).unwrap();
    fs::remove_file(m.path("state/status.json")).unwrap();
    let out = m.run(&[]);
    assert_eq!(
        said(&out),
        (
            Some(1),
            String::new(),
            format!(
                "install: cannot change owner\nbox-update: {}: couldn't be made\n",
                m.path("scratch").display()
            )
        )
    );
    assert_eq!(
        m.fake("install"),
        format!("-d -o sam -g users {}\n", m.path("scratch").display())
    );
    assert!(!m.path("state/status.json").exists());
    assert_eq!(m.fake("others"), "", "nothing past the clone");
}

/// git, in `at`, as the test: what it printed.
fn git(at: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(at)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.org")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.org")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

/// main, in the bare repo `origin` stands for, moved on by a commit of
/// `other`'s: the commit.
fn lands(other: &Path, message: &str) -> String {
    git(other, &["commit", "-q", "--allow-empty", "-m", message]);
    git(other, &["push", "-q", "origin", "HEAD:main"]);
    git(other, &["rev-parse", "HEAD"])
}

#[test]
fn vm_test_builds_its_derivation_only_while_main_is_where_it_was_and_when_told() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    git(d, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    git(d, &["clone", "-q", "origin.git", "work"]);
    git(d, &["clone", "-q", "origin.git", "other"]);
    let other = d.join("other");
    let main = lands(&other, "one");
    let work = d.join("work");
    // nix: an evaluation says the derivation (or dies, with eval-dies
    // there), and a build says what it built and exits 3.
    let bin = d.join("bin");
    fs::create_dir(&bin).unwrap();
    burrow_test::executable(
        bin.join("nix"),
        format!(
            "#!/bin/sh\ncase $1 in\n  eval) [ ! -e {d}/eval-dies ] || kill -9 $$; [ \"$2 $3\" = \"--raw REF.drvPath\" ] || exit 9; printf {d}/x-test.drv ;;\n  build) echo \"built $*\"; exit 3 ;;\nesac\n",
            d = d.display()
        ),
    );
    let drv = d.join("x-test.drv").display().to_string();
    fs::write(&drv, "").unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let word = |main: &str, answer: &str| {
        let mut c = burrow_test::command(program())
            .args(["vm-test"])
            .arg(&work)
            .args([main, "REF"])
            .env("PATH", &path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write as _;
        // No answer at all: its stdin closed with nothing on it.
        let mut to = c.stdin.take().unwrap();
        if answer != "<closed>" {
            let _ = writeln!(to, "{answer}");
        }
        drop(to);
        c.wait_with_output().unwrap()
    };
    // Still main: it says its slot and its derivation, then builds it, as
    // itself (its exit is nix's), all it says going to the log.
    let out = word(&main, "build");
    assert_eq!(
        said(&out),
        (
            Some(3),
            format!("in a slot\ndrv {drv}\n"),
            format!("built build --no-link -L --max-jobs 1 {drv}^*\n")
        )
    );
    // A derivation a garbage collection took since: the test, evaluated
    // again.
    fs::remove_file(&drv).unwrap();
    let out = word(&main, "build");
    assert_eq!(
        said(&out).2,
        "built build --no-link -L --max-jobs 1 REF\n".to_string()
    );
    fs::write(&drv, "").unwrap();
    // Told to skip it: nothing built.
    let out = word(&main, "skip");
    assert_eq!(
        said(&out),
        (Some(0), format!("in a slot\ndrv {drv}\n"), String::new())
    );
    // No answer, or one that's neither: an error, below a kill's 129, and
    // nothing built.
    for answer in ["<closed>", "maybe", ""] {
        let out = word(&main, answer);
        let (code, stdout, stderr) = said(&out);
        assert_eq!(code, Some(3), "{answer:?}: {stderr}");
        assert_eq!(stdout, format!("in a slot\ndrv {drv}\n"), "{answer:?}");
        assert!(
            stderr.contains("nothing built, and no pass"),
            "{answer:?}: {stderr}"
        );
        assert!(!stderr.contains("built build"), "{answer:?}: {stderr}");
    }
    // Its evaluation killed: it says so.
    fs::write(d.join("eval-dies"), "").unwrap();
    let out = word(&main, "build");
    assert_eq!(
        said(&out),
        (Some(1), "in a slot\nkilled\n".into(), String::new())
    );
    fs::remove_file(d.join("eval-dies")).unwrap();

    // main moved: nothing evaluated or built, and the clone has heard
    // where it went.
    let now = lands(&other, "two");
    let out = word(&main, "build");
    assert_eq!(
        said(&out),
        (
            Some(1),
            "in a slot\n".into(),
            format!("main moved to {now}: not testing a tree on {main}\n")
        )
    );
    assert_eq!(git(&work, &["rev-parse", "refs/remotes/origin/main"]), now);

    // Not a commit, or not its three words: a usage, and nothing run.
    for words in [&["HEAD", "REF"][..], &[&now], &[&now, "REF", "more"]] {
        let out = burrow_test::command(program())
            .arg("vm-test")
            .arg(&work)
            .args(words)
            .env("PATH", &path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{words:?}");
    }
}

#[test]
fn covers_config_is_validated_before_running() {
    let m = Machine::new();
    let cfg_path = m.path("config.json");
    let mut cfg: serde_json::Value = serde_json::from_slice(&fs::read(&cfg_path).unwrap()).unwrap();
    cfg["covers"] = serde_json::json!({
        "cn": m.path("bin/cn"),
        "config": m.path("gate-reuse.json"),
        "ledger": m.path("ledger"),
        "repo": "sam/homelab",
    });
    fs::write(&cfg_path, cfg.to_string()).unwrap();
    let out = m.run(&["status"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");

    cfg["covers"]["bogus"] = serde_json::json!(true);
    fs::write(&cfg_path, cfg.to_string()).unwrap();
    let out = m.run(&["status"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(said(&out).2.contains("unknown field `bogus`"), "{out:?}");
}
