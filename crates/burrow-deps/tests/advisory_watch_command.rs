//! advisory-watch as its unit runs it: the config file, a stand-in for
//! each program it runs (each keeps how it was run, in FAKE), the projects'
//! checkouts, and KEV's list on a local port.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex, OnceLock};

fn program() -> &'static str {
    burrow_test::program!("advisory-watch")
}

use burrow_test::executable as script;

/// Shared stand-ins, installed by burrow_test and cached for the test binary.
fn stand_ins() -> &'static Path {
    static BIN: OnceLock<tempfile::TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin = tempfile::tempdir().unwrap();
        let b = bin.path();
        burrow_test::permissions(b, 0o755);
        // Runs it as it is, and never under itself.
        script(
            b.join("sudo"),
            r#"#!/bin/sh
echo "$*" >>"$FAKE/sudo"
[ "$IN_SUDO" = "" ] && [ "$1" = -- ] || exit 9
shift
IN_SUDO=1 exec "$@"
"#,
        );
        script(
            b.join("runuser"),
            r#"#!/bin/sh
[ "$1" = -u ] && [ "$3" = -- ] || exit 9
echo "$2 ${XDG_RUNTIME_DIR-unset} ${4##*/}" >>"$FAKE/runuser"
shift 3
exec "$@"
"#,
        );
        script(
            b.join("nix-store"),
            r#"#!/bin/sh
echo "$*" >>"$FAKE/nix-store"
cat "$FAKE/store"
exit "$(cat "$FAKE/store-exit" 2>/dev/null || echo 0)"
"#,
        );
        script(
            b.join("vulnix"),
            r#"#!/bin/sh
echo "$*" >>"$FAKE/vulnix"
[ "$3" != --whitelist ] || cat "$4" >"$FAKE/vulnix-whitelist"
[ ! -e "$FAKE/vulnix.json" ] || cat "$FAKE/vulnix.json"
echo noise >&2
exit "$(cat "$FAKE/vulnix-exit" 2>/dev/null || echo 0)"
"#,
        );
        script(
            b.join("osv-scanner"),
            r#"#!/bin/sh
for d; do :; done
echo "$*" >>"$FAKE/osv-scanner"
[ ! -e "$d/osv.json" ] || cat "$d/osv.json"
echo noise >&2
exit "$(cat "$d/osv-exit" 2>/dev/null || echo 0)"
"#,
        );
        // Prints the tree in the lockfile's directory's cargo-tree, and
        // fails where there's none.
        script(
            b.join("cargo"),
            r#"#!/bin/sh
for m; do :; done
echo "$(pwd) $*" >>"$FAKE/cargo"
d=${m%/Cargo.toml}
[ -e "$d/cargo-tree" ] || { echo "error: no" >&2; exit 101; }
cat "$d/cargo-tree"
"#,
        );
        // Keeps each job's words and its task, and says its id.
        script(
            b.join("proj"),
            r#"#!/bin/sh
if [ -e "$FAKE/proj-exit" ]; then echo "proj: no" >&2; exit "$(cat "$FAKE/proj-exit")"; fi
n=$(( $(cat "$FAKE/jobs" 2>/dev/null || echo 0) + 1 ))
echo "$n" >"$FAKE/jobs"
words=
i=0
for a; do
  i=$((i + 1))
  if [ "$i" -lt "$#" ]; then words="$words $a"; else printf '%s' "$a" >"$FAKE/job-$n.task"; fi
done
echo "${words# }" >"$FAKE/job-$n.words"
echo "job-$n"
"#,
        );
        bin
    })
    .path()
}

/// KEV's list on a local port: /NAME is the file NAME in `dir`, with the
/// status in NAME.status if there's one (and NAME.location as where it
/// moved to).
struct Kev {
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Kev {
    fn serve(dir: PathBuf) -> Kev {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&asked);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                }
                kept.lock().unwrap().push(path.clone());
                let file = dir.join(path.trim_start_matches('/'));
                let status = fs::read_to_string(file.with_extension("status")).ok();
                let location = fs::read_to_string(file.with_extension("location"))
                    .map_or(String::new(), |l| format!("Location: {l}\r\n"));
                let (code, body) = match status {
                    Some(code) => (code.trim().to_owned(), fs::read(&file).unwrap_or_default()),
                    None => {
                        fs::read(&file).map_or(("404".into(), Vec::new()), |b| ("200".into(), b))
                    }
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {code} X\r\n{location}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        Kev { url, asked }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

fn kev_list(entries: &[(&str, &str, &str)]) -> String {
    let list: Vec<_> = entries
        .iter()
        .map(|(cve, vendor, product)| {
            serde_json::json!({"cveID": cve, "vendorProject": vendor, "product": product,
                "vulnerabilityName": format!("{product} bug"), "dateAdded": "2026-01-01"})
        })
        .collect();
    serde_json::json!({ "catalogVersion": "1", "vulnerabilities": list }).to_string()
}

fn osv_list(lock: &Path, found: &[(&str, &str)]) -> String {
    let packages: Vec<_> = found
        .iter()
        .map(|(id, pkg)| {
            serde_json::json!({"package": {"name": pkg, "version": "1.0", "ecosystem": "crates.io"},
                "groups": [{"ids": [id], "max_severity": "7.5"}]})
        })
        .collect();
    serde_json::json!({"results": [{"source": {"path": lock}, "packages": packages}]}).to_string()
}

struct Machine {
    dir: tempfile::TempDir,
    kev: Kev,
}

impl Machine {
    /// A machine with openssl and exim installed, its own project `box`, and
    /// `app`; KEV's list at the second place it looks, the first refusing.
    fn new() -> Machine {
        Machine::with_kev(&["first.json", "second.json"])
    }

    fn with_kev(places: &[&str]) -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for p in [
            "src/box/.git",
            "src/app/.git",
            "src/.hidden/.git",
            "src/plain",
            "src/wt",
            "fake",
            "www",
        ] {
            fs::create_dir_all(d.join(p)).unwrap();
        }
        fs::write(
            d.join("src/wt/.git"),
            "gitdir: /src/app/.git/worktrees/wt\n",
        )
        .unwrap();
        let hash = "0123456789abcdfghijklmnpqrsvwxyz";
        fs::write(
            d.join("fake/store"),
            format!("/nix/store/{hash}-openssl-3.0.15\n/nix/store/{hash}-exim-4.98\n/nix/store/{hash}-etc\n"),
        )
        .unwrap();
        let kev = Kev::serve(d.join("www"));
        // A refusal with a list in it isn't the list.
        fs::write(d.join("www/first.status"), "403").unwrap();
        fs::write(
            d.join("www/first.json"),
            kev_list(&[("CVE-5", "Exim", "Exim")]),
        )
        .unwrap();
        let places: Vec<String> = places.iter().map(|p| format!("{}/{p}", kev.url)).collect();
        let b = stand_ins();
        let config = serde_json::json!({
            "state": d.join("state"), "src": d.join("src"), "user": "sam", "project": "box",
            "host": "boxhost", "channel": "nixos-26.05", "update": "box-update", "flake": d.join("src/box"),
            "owner": "Sam", "notify": "box-notify", "boot": null, "train": false,
            "checks": ["rehearsal"], "system": "x86_64-linux", "app": "box-bot", "kev": places,
            "notAffected": [],
            "tools": {
                "sudo": b.join("sudo"), "runuser": b.join("runuser"), "nixStore": b.join("nix-store"),
                "vulnix": b.join("vulnix"), "osvScanner": b.join("osv-scanner"), "cargo": b.join("cargo"),
                "proj": b.join("proj"),
            },
        });
        fs::write(d.join("config.json"), config.to_string()).unwrap();
        let m = Machine { dir, kev };
        m.set_kev(&[
            ("CVE-1", "OpenSSL", "OpenSSL"),
            ("CVE-2", "Google", "Chrome"),
        ]);
        m.set_osv("box", &[]);
        m.set_osv("app", &[("RUSTSEC-1", "rustls")]);
        // What cargo builds in each: every crate the tests find.
        for (p, crates) in [("app", "rustls v1.0\nidna v1.0"), ("box", "serde v1.0")] {
            fs::write(
                m.path(&format!("src/{p}/cargo-tree")),
                format!("{p} v0.1.0\n{crates}\n"),
            )
            .unwrap();
        }
        m.set_vulnix(r#"[{"pname": "exim", "name": "exim-4.98", "affected_by": ["CVE-9"], "cvssv3_basescore": {"CVE-9": 9.8}}]"#);
        m
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    fn set_kev(&self, entries: &[(&str, &str, &str)]) {
        fs::write(self.path("www/second.json"), kev_list(entries)).unwrap();
    }

    fn set_osv(&self, project: &str, found: &[(&str, &str)]) {
        fs::write(
            self.path(&format!("src/{project}/osv.json")),
            osv_list(&self.path(&format!("src/{project}/Cargo.lock")), found),
        )
        .unwrap();
    }

    fn set_vulnix(&self, json: &str) {
        fs::write(self.path("fake/vulnix.json"), json).unwrap();
    }

    /// The config's `notAffected`, as the module writes it.
    fn set_not_affected(&self, list: serde_json::Value) {
        let path = self.path("config.json");
        let mut config: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        config["notAffected"] = list;
        fs::write(path, config.to_string()).unwrap();
    }

    /// It, as root starts it.
    fn command(&self, words: &[&str]) -> Command {
        let mut c = Command::new(program());
        c.arg(self.path("config.json"))
            .args(words)
            .env("FAKE", self.path("fake"))
            .env("XDG_RUNTIME_DIR", "/run/user/0")
            .env_remove("IN_SUDO");
        c
    }

    fn run(&self, words: &[&str]) -> Output {
        self.command(words).output().unwrap()
    }

    fn pass(&self) -> Output {
        let out = self.run(&[]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn fake(&self, name: &str) -> String {
        fs::read_to_string(self.path(&format!("fake/{name}"))).unwrap_or_default()
    }

    fn state(&self, name: &str) -> String {
        fs::read_to_string(self.path(&format!("state/{name}"))).unwrap_or_default()
    }

    /// Each job proj was asked for: its words, and its task.
    fn jobs(&self) -> Vec<(String, String)> {
        let n: usize = self.fake("jobs").trim().parse().unwrap_or(0);
        (1..=n)
            .map(|i| {
                let words = self.fake(&format!("job-{i}.words")).trim_end().to_owned();
                (words, self.fake(&format!("job-{i}.task")))
            })
            .collect()
    }

    fn seen(&self) -> Vec<String> {
        self.state("seen").lines().map(str::to_owned).collect()
    }
}

/// A job's words, its key put as KEY, and that key, which is the one all it
/// was started with (its task too) gives.
fn keyed((words, task): &(String, String)) -> (String, String) {
    let words: Vec<&str> = words.split(' ').collect();
    let at = words.iter().position(|w| *w == "--key").expect("a --key");
    assert_eq!(words[at + 2], "--join", "{words:?}");
    let key = words[at + 1].to_owned();
    let start: Vec<&str> = words[1..at]
        .iter()
        .chain(&words[at + 3..])
        .copied()
        .chain([task.as_str()])
        .collect();
    assert_eq!(key, burrow_deps::advisory_watch::pass::job_key(&start));
    let mut shown = words.clone();
    shown[at + 1] = "KEY";
    (shown.join(" "), key)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn root() -> bool {
    rustix::process::geteuid().is_root()
}

/// The log's lines without their dates.
fn undated(log: &str) -> Vec<String> {
    log.lines()
        .map(|l| {
            let (date, rest) = l.split_once(' ').unwrap();
            assert!(
                jiff::Timestamp::strptime("%Y-%m-%dT%H:%M:%S%:z", date).is_ok(),
                "{l}"
            );
            rest.to_owned()
        })
        .collect()
}

#[test]
fn a_first_pass_only_records_what_is_there() {
    let m = Machine::new();
    let out = m.pass();
    assert_eq!(stdout(&out), "");
    assert!(m.jobs().is_empty());
    assert_eq!(
        m.seen(),
        [
            "kev:CVE-1",
            "vulnix:CVE-9:exim-4.98",
            "osv:app:RUSTSEC-1:rustls"
        ]
    );
    for b in ["kev", "vulnix", "osv-app", "osv-box"] {
        assert!(m.path(&format!("state/baseline-{b}")).exists(), "{b}");
    }
    assert_eq!(m.state("log"), "");
    assert_eq!(m.fake("nix-store"), "-qR /run/current-system\n");
    assert_eq!(m.fake("vulnix"), "--system --json\n");
    // Checkouts of their own only, by name; as the user, without root's runtime dir.
    let src = m.path("src");
    assert_eq!(
        m.fake("osv-scanner"),
        format!(
            "scan source --recursive --format json {0}/app\nscan source --recursive --format json {0}/box\n",
            src.display()
        )
    );
    // app's Cargo.lock had a finding, so cargo was asked what it builds.
    assert_eq!(
        m.fake("runuser"),
        "sam unset osv-scanner\nsam unset cargo\nsam unset osv-scanner\n"
    );
    assert_eq!(m.kev.asked(), ["/first.json", "/second.json"]);
    // KEV's refusal at the first place isn't news when the second had it,
    // and what the scanners say on stderr is theirs.
    assert_eq!(stderr(&out), "");
    // Root starts it as it is; anyone else, through sudo (a_pass_started_as_anyone_else_goes_through_sudo).
    assert_eq!(m.fake("sudo").is_empty(), root());
}

#[test]
fn a_later_pass_hands_whats_new_to_each_projects_job() {
    let m = Machine::new();
    m.pass();
    m.set_kev(&[
        ("CVE-1", "OpenSSL", "OpenSSL"),
        ("CVE-3", "Exim", "Exim"),
        ("CVE-4", "Linux", "Kernel"),
    ]);
    m.set_osv("app", &[("RUSTSEC-1", "rustls"), ("RUSTSEC-2", "idna")]);
    m.set_osv("box", &[("RUSTSEC-3", "serde")]);
    m.pass();
    let jobs = m.jobs();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    // Each held under all it's started with, its task, which says its
    // findings, too, joining the job at work started the same, if one is.
    let (words, app) = keyed(&jobs[0]);
    assert_eq!(
        words,
        "run --first --role advisory --app box-bot --key KEY --join app"
    );
    assert!(
        jobs[0].1.starts_with(
            "advisory-watch found new vulnerabilities in this project's dependencies (osv-scanner):\n\
             - RUSTSEC-2 in idna 1.0 (severity 7.5)\n\nRenovate opens"
        ),
        "{}",
        jobs[0].1
    );
    let (words, boxed) = keyed(&jobs[1]);
    assert!(boxed.starts_with("advisory/") && boxed != app, "{boxed}");
    assert_eq!(
        words,
        "run --first --role advisory --app box-bot --key KEY --join box"
    );
    assert!(
        jobs[1].1.starts_with(
            "advisory-watch found new vulnerabilities in what boxhost runs:\n\
             - CVE-3 (KNOWN EXPLOITED): Exim bug\n\
             - CVE-4 (KNOWN EXPLOITED): Kernel bug\n\
             - RUSTSEC-3 in serde 1.0 (severity 7.5)\n\nFor each one:"
        ),
        "{}",
        jobs[1].1
    );
    assert_eq!(
        undated(&m.state("log")),
        [
            "box\tCVE-3 (KNOWN EXPLOITED): Exim bug",
            "box\tCVE-4 (KNOWN EXPLOITED): Kernel bug",
            "app\tRUSTSEC-2 in idna 1.0 (severity 7.5)",
            "box\tRUSTSEC-3 in serde 1.0 (severity 7.5)",
            "app: handed to Claude, proj log job-1",
            "box: handed to Claude, proj log job-2",
        ]
    );
    // Seen as each job took it.
    assert!(m.seen().ends_with(&[
        "osv:app:RUSTSEC-2:idna".to_owned(),
        "kev:CVE-3".to_owned(),
        "kev:CVE-4".to_owned(),
        "osv:box:RUSTSEC-3:serde".to_owned(),
    ]));
    assert!(
        m.fake("runuser")
            .ends_with("sam unset proj\nsam unset proj\n")
    );
    // Nothing new, nothing handed over.
    m.pass();
    assert_eq!(m.jobs().len(), 2);
    // Something new for box while its job is at work is another job, told
    // only what's new: started otherwise, so held under another key, never
    // joined to the job told what it had before.
    m.set_kev(&[
        ("CVE-1", "OpenSSL", "OpenSSL"),
        ("CVE-3", "Exim", "Exim"),
        ("CVE-4", "Linux", "Kernel"),
        ("CVE-5", "Exim", "Exim"),
    ]);
    m.pass();
    let jobs = m.jobs();
    assert_eq!(jobs.len(), 3, "{jobs:?}");
    let (words, again) = keyed(&jobs[2]);
    assert_eq!(
        words,
        "run --first --role advisory --app box-bot --key KEY --join box"
    );
    assert!(
        jobs[2].1.contains("- CVE-5 (KNOWN EXPLOITED)"),
        "{}",
        jobs[2].1
    );
    assert!(!jobs[2].1.contains("CVE-3"), "{}", jobs[2].1);
    assert_ne!(again, boxed);
}

#[test]
fn a_crate_in_a_cargo_lock_counts_only_when_cargo_builds_it() {
    let m = Machine::new();
    m.pass();
    let app = m.path("src/app");
    fs::write(
        app.join("cargo-tree"),
        format!(
            "app v0.1.0 ({})\nrustls v1.0\n\nidna v1.0 (*)\n",
            app.display()
        ),
    )
    .unwrap();
    m.set_osv(
        "app",
        &[
            ("RUSTSEC-1", "rustls"),
            ("RUSTSEC-2", "idna"),
            ("RUSTSEC-4", "chrono"),
        ],
    );
    m.pass();
    let jobs = m.jobs();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert!(
        jobs[0].1.starts_with(
            "advisory-watch found new vulnerabilities in this project's dependencies (osv-scanner):\n\
             - RUSTSEC-2 in idna 1.0 (severity 7.5)\n\n"
        ),
        "{}",
        jobs[0].1
    );
    // Not seen: a feature that turns it on later still gets it a job.
    assert!(!m.seen().contains(&"osv:app:RUSTSEC-4:chrono".to_owned()));
    // Once for the lockfile, as the user, from / (never reading the
    // checkout's own cargo config), never changing it or fetching.
    let lines: Vec<String> = m.fake("cargo").lines().map(str::to_owned).collect();
    assert_eq!(
        lines.last().unwrap(),
        &format!(
            "/ tree --workspace --edges normal,build,dev --target all --all-features \
             --prefix none --format {{p}} --locked --offline --quiet --manifest-path {}/Cargo.toml",
            app.display()
        )
    );
    assert_eq!(lines.len(), 2, "{lines:?}");
    // Nothing new: cargo isn't asked again for what's known, but chrono
    // isn't known, so it still is.
    m.pass();
    assert_eq!(m.fake("cargo").lines().count(), 3);
    assert_eq!(m.jobs().len(), 1);
    // A feature turns chrono on: now it's a job.
    fs::write(
        app.join("cargo-tree"),
        format!(
            "app v0.1.0 ({})\nrustls v1.0\nidna v1.0\nchrono v1.0\n",
            app.display()
        ),
    )
    .unwrap();
    m.pass();
    let jobs = m.jobs();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    assert!(
        jobs[1]
            .1
            .contains("- RUSTSEC-4 in chrono 1.0 (severity 7.5)\n"),
        "{}",
        jobs[1].1
    );
    // Cargo that can't say leaves every finding counting.
    fs::remove_file(app.join("cargo-tree")).unwrap();
    m.set_osv("app", &[("RUSTSEC-5", "unbuilt")]);
    let out = m.pass();
    assert_eq!(m.jobs().len(), 3);
    assert!(
        stderr(&out).contains("its findings all count"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_job_that_cant_start_waits_for_the_next_pass() {
    let m = Machine::new();
    m.pass();
    m.set_kev(&[("CVE-3", "Exim", "Exim")]);
    fs::write(m.path("fake/proj-exit"), "1").unwrap();
    let out = m.pass();
    assert_eq!(
        stderr(&out),
        "proj: no\nadvisory-watch: box: proj run: exit status: 1\n"
    );
    assert!(m.jobs().is_empty());
    assert!(!m.seen().contains(&"kev:CVE-3".to_owned()));
    let report = stdout(&m.run(&["report"]));
    assert!(
        report.ends_with("\nNot handed to a job yet (each pass tries again):\n- box: CVE-3 (KNOWN EXPLOITED): Exim bug\n"),
        "{report}"
    );
    // Taken, though KEV no longer lists it; found once.
    fs::remove_file(m.path("fake/proj-exit")).unwrap();
    m.set_kev(&[]);
    m.pass();
    let jobs = m.jobs();
    assert_eq!(jobs.len(), 1);
    assert!(
        jobs[0]
            .1
            .contains("\n- CVE-3 (KNOWN EXPLOITED): Exim bug\n\n"),
        "{}",
        jobs[0].1
    );
    assert_eq!(
        undated(&m.state("log")),
        [
            "box\tCVE-3 (KNOWN EXPLOITED): Exim bug",
            "box: not handed to Claude (proj run: exit status: 1); the next pass tries again",
            "box: handed to Claude, proj log job-1",
        ]
    );
    assert!(m.seen().contains(&"kev:CVE-3".to_owned()));
    assert!(!stdout(&m.run(&["report"])).contains("Not handed"));
}

#[test]
fn a_project_whose_checkout_has_gone_drops_what_it_had_waiting() {
    let m = Machine::new();
    m.pass();
    m.set_osv("app", &[("RUSTSEC-2", "idna")]);
    fs::write(m.path("fake/proj-exit"), "1").unwrap();
    m.pass();
    fs::remove_file(m.path("fake/proj-exit")).unwrap();
    fs::remove_dir_all(m.path("src/app/.git")).unwrap();
    m.pass();
    assert!(m.jobs().is_empty());
    assert!(
        m.state("log")
            .ends_with(" app: its checkout is gone, so what it had waiting is dropped\n"),
        "{}",
        m.state("log")
    );
    // The machine's own project isn't dropped: its job is still asked for.
    m.set_kev(&[("CVE-3", "Exim", "Exim")]);
    fs::remove_dir_all(m.path("src/box/.git")).unwrap();
    m.pass();
    assert_eq!(m.jobs().len(), 1);
    assert_eq!(
        keyed(&m.jobs()[0]).0,
        "run --first --role advisory --app box-bot --key KEY --join box"
    );
    // Back, it's new again.
    fs::create_dir(m.path("src/app/.git")).unwrap();
    m.pass();
    let jobs = m.jobs();
    assert_eq!(jobs.len(), 2);
    assert!(
        jobs[1]
            .1
            .contains("\n- RUSTSEC-2 in idna 1.0 (severity 7.5)\n"),
        "{}",
        jobs[1].1
    );
}

#[test]
fn vulnix_runs_once_a_day() {
    let m = Machine::new();
    m.pass();
    let day = m.state("vulnix-day");
    assert!(
        jiff::civil::Date::strptime("%Y-%m-%d\n", &day).is_ok(),
        "{day}"
    );
    m.set_vulnix(r#"[{"pname": "exim", "name": "exim-4.98", "affected_by": ["CVE-9", "CVE-10"], "cvssv3_basescore": {"CVE-9": 9.8, "CVE-10": 8.1}}]"#);
    m.pass();
    // Unless the day turned between the two.
    if m.state("vulnix-day") == day {
        assert_eq!(m.fake("vulnix"), "--system --json\n");
        assert!(m.jobs().is_empty());
    }
    fs::write(m.path("state/vulnix-day"), "2000-01-01\n").unwrap();
    m.pass();
    assert_ne!(m.state("vulnix-day"), "2000-01-01\n");
    let jobs = m.jobs();
    assert_eq!(jobs.len(), 1);
    assert!(
        jobs[0].1.contains("\n- CVE-10 in exim-4.98 (CVSS 8.1)\n\n"),
        "{}",
        jobs[0].1
    );
}

#[test]
fn what_a_source_found_counts_whatever_its_exit() {
    let m = Machine::new();
    fs::write(m.path("fake/vulnix-exit"), "2").unwrap();
    fs::write(m.path("src/app/osv-exit"), "1").unwrap();
    m.pass();
    assert!(m.seen().contains(&"vulnix:CVE-9:exim-4.98".to_owned()));
    assert!(m.seen().contains(&"osv:app:RUSTSEC-1:rustls".to_owned()));
}

#[test]
fn a_source_it_cant_read_is_passed_over_and_tried_again() {
    let m = Machine::with_kev(&["first.json", "moved.json"]);
    fs::write(m.path("www/moved.status"), "301").unwrap();
    fs::write(m.path("www/moved.location"), "/second.json").unwrap();
    fs::remove_file(m.path("fake/vulnix.json")).unwrap();
    fs::write(m.path("fake/vulnix-exit"), "1").unwrap();
    fs::write(m.path("src/app/osv.json"), "not json").unwrap();
    fs::remove_file(m.path("src/box/osv.json")).unwrap();
    fs::write(m.path("src/box/osv-exit"), "128").unwrap();
    let out = m.pass();
    let err = stderr(&out);
    for said in [
        "advisory-watch: KEV: http://127.0.0.1:",
        "/first.json: HTTP 403",
        "/moved.json: HTTP 301",
        "advisory-watch: vulnix: exit status: 1",
        "/src/app: its output doesn't read",
    ] {
        assert!(err.contains(said), "{said}: {err}");
    }
    // A checkout with nothing osv-scanner reads is no news.
    assert!(!err.contains("/src/box"), "{err}");
    // The redirect wasn't followed.
    assert_eq!(m.kev.asked(), ["/first.json", "/moved.json"]);
    assert_eq!(m.seen(), Vec::<String>::new());
    for b in ["kev", "vulnix", "osv-app", "osv-box"] {
        assert!(!m.path(&format!("state/baseline-{b}")).exists(), "{b}");
    }
    assert!(!m.path("state/vulnix-day").exists());
    // Once they can be read, it's their first pass.
    fs::remove_file(m.path("www/moved.status")).unwrap();
    burrow_test::copy_file(m.path("www/second.json"), m.path("www/moved.json"));
    m.set_vulnix("[]");
    fs::remove_file(m.path("fake/vulnix-exit")).unwrap();
    m.set_osv("app", &[("RUSTSEC-1", "rustls")]);
    m.pass();
    assert!(m.jobs().is_empty());
    assert_eq!(m.seen(), ["kev:CVE-1", "osv:app:RUSTSEC-1:rustls"]);
}

#[test]
fn a_pass_started_as_anyone_else_goes_through_sudo() {
    let m = Machine::new();
    let mut c = m.command(&[]);
    // From a shell that came from sudo (sudo -iu dev) too.
    c.env("SUDO_UID", "1000");
    if root() {
        // As nobody, who may write the state and read the rest.
        for p in ["", "state", "src", "fake", "www"] {
            fs::create_dir_all(m.path(p)).unwrap();
            burrow_test::permissions(m.path(p), 0o777);
        }
        c.uid(65534).gid(65534);
    }
    let out = c.output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        m.fake("sudo"),
        format!(
            "-- {program} {} __through-sudo\n",
            m.path("config.json").display(),
            program = program()
        )
    );
    assert_eq!(m.seen().len(), 3);
}

#[test]
fn one_pass_at_a_time() {
    let m = Machine::new();
    let held = burrow_deps::advisory_watch::state::lock(&m.path("state")).unwrap();
    let out = m.pass();
    assert_eq!(
        stdout(&out),
        "advisory-watch: another pass is running, so this one does nothing\n"
    );
    assert_eq!(m.fake("nix-store"), "");
    drop(held);
    m.pass();
    assert_eq!(m.seen().len(), 3);
}

#[test]
fn a_report_only_reads() {
    let m = Machine::new();
    let out = m.run(&["report"]);
    assert!(out.status.success());
    assert_eq!(stdout(&out), "nothing seen yet\n");
    assert!(!m.path("state").exists());
    assert_eq!(m.fake("sudo"), "");
    m.pass();
    m.set_kev(&[("CVE-3", "Exim", "Exim")]);
    m.pass();
    let full = m
        .command(&["report"])
        .stdout(fs::File::create("/dev/full").unwrap())
        .output()
        .unwrap();
    assert_eq!(full.status.code(), Some(1));
    assert!(
        stderr(&full).starts_with("advisory-watch: stdout: "),
        "{}",
        stderr(&full)
    );
    let out = stdout(&m.run(&["report"]));
    assert_eq!(
        undated(&out),
        [
            "box\tCVE-3 (KNOWN EXPLOITED): Exim bug",
            "box: handed to Claude, proj log job-1"
        ]
    );
}

const WHY: &str = "a web app's plugin that shares the name";

#[test]
fn vulnix_is_handed_what_isnt_affected_as_its_whitelist() {
    let m = Machine::new();
    m.set_not_affected(serde_json::json!([
        {"package": "gizmo", "cves": ["CVE-2099-0002", "CVE-2099-0001"], "reason": WHY},
        {"package": "orc-tools", "cves": ["CVE-2099-0005"], "reason": "a \"DB\" format"},
        {"package": "gizmo", "cves": ["CVE-2099-0003"], "reason": "another product, too"},
    ]));
    let whitelist = "[\"gizmo\"]\n\
        cve = [\"CVE-2099-0001\", \"CVE-2099-0002\", \"CVE-2099-0003\"]\n\
        comment = [\"a web app's plugin that shares the name\", \"another product, too\"]\n\
        \n\
        [\"orc-tools\"]\n\
        cve = [\"CVE-2099-0005\"]\n\
        comment = [\"a \\\"DB\\\" format\"]\n";
    // What it says it hands vulnix, it says without a pass.
    let out = m.run(&["not-affected"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), whitelist);
    assert!(!m.path("state").exists());
    m.pass();
    let kept = m.path("state/not-affected.toml");
    assert_eq!(
        m.fake("vulnix"),
        format!("--system --json --whitelist {}\n", kept.display())
    );
    assert_eq!(m.fake("vulnix-whitelist"), whitelist);
    assert_eq!(m.state("not-affected.toml"), whitelist);
    // A list that's emptied hands vulnix none, and keeps none.
    m.set_not_affected(serde_json::json!([]));
    fs::write(m.path("state/vulnix-day"), "2000-01-01\n").unwrap();
    m.pass();
    assert!(m.fake("vulnix").ends_with("\n--system --json\n"));
    assert!(!kept.exists());
    assert_eq!(stdout(&m.run(&["not-affected"])), "");
}

#[test]
fn a_not_affected_entry_holds_for_a_name_with_its_cves_and_why_or_nothing_runs() {
    let m = Machine::new();
    for (entry, why) in [
        (
            serde_json::json!({"package": "gizmo-1.98.1", "cves": ["CVE-2099-0001"], "reason": WHY}),
            "`gizmo-1.98.1` names version `1.98.1`",
        ),
        (
            serde_json::json!({"package": "gizmo-1.99.1-x86_64-unknown-linux-gnu", "cves": ["CVE-2099-0001"], "reason": WHY}),
            "`gizmo-1.99.1-x86_64-unknown-linux-gnu` names version `1.99.1-x86_64-unknown-linux-gnu`",
        ),
        (
            serde_json::json!({"package": "gizmo", "cves": ["CVE-2099-0001"], "reason": " \n"}),
            "`gizmo` gives no reason",
        ),
        (
            serde_json::json!({"package": "gizmo", "cves": ["CVE-2099-0001"]}),
            "missing field `reason`",
        ),
        (
            serde_json::json!({"package": "gizmo", "cves": [], "reason": WHY}),
            "`gizmo` lists no CVEs",
        ),
        (
            serde_json::json!({"package": "*", "cves": ["CVE-2099-0001"], "reason": WHY}),
            "`*` isn't a package's name",
        ),
        (
            serde_json::json!({"package": "gizmo", "cves": ["CVE-2099-0001"], "reason": WHY, "version": "1.98.1"}),
            "unknown field `version`",
        ),
    ] {
        m.set_not_affected(serde_json::json!([entry]));
        for words in [&[][..], &["report"], &["not-affected"]] {
            let out = m.run(words);
            assert_eq!(out.status.code(), Some(2), "{entry} {words:?}");
            assert!(stderr(&out).contains(why), "{}", stderr(&out));
            assert_eq!(stdout(&out), "");
        }
    }
    assert_eq!(m.fake("sudo"), "");
    assert_eq!(m.fake("nix-store"), "");
    assert_eq!(m.fake("vulnix"), "");
    assert!(!m.path("state").exists());
}

#[test]
fn what_fails_a_pass() {
    let m = Machine::new();
    fs::write(m.path("fake/store-exit"), "1").unwrap();
    let out = m.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("advisory-watch: nix-store -qR /run/current-system: exit status: 1")
    );
    assert_eq!(m.fake("vulnix"), "");
    fs::remove_file(m.path("fake/store-exit")).unwrap();
    // State it can't keep.
    fs::remove_dir_all(m.path("state")).unwrap();
    fs::write(m.path("state"), "").unwrap();
    let out = m.run(&[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("/state"), "{}", stderr(&out));
}

#[test]
fn usage() {
    let m = Machine::new();
    for words in [&["report", "now"][..], &["status"], &["--report"]] {
        let out = m.run(words);
        assert_eq!(out.status.code(), Some(2), "{words:?}");
        assert_eq!(
            stderr(&out),
            "usage: advisory-watch [report | not-affected]\n"
        );
    }
    let out = Command::new(program()).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        "usage: advisory-watch CONFIG [report | not-affected]\n"
    );
    let mut config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(m.path("config.json")).unwrap()).unwrap();
    config["extra"] = 1.into();
    fs::write(m.path("config.json"), config.to_string()).unwrap();
    let out = m.run(&["report"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("unknown field `extra`"),
        "{}",
        stderr(&out)
    );
    assert_eq!(m.fake("nix-store"), "");
    assert_eq!(m.fake("sudo"), "");
}
