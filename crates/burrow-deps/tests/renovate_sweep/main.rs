//! renovate-sweep on a machine made of files, with stand-ins for gh, git,
//! proj and the notifier: which Renovate PRs go to a job, what the owner's
//! notices list, which verdicts count, and the lock file refreshes that
//! only wait for their releases to be old enough. What the sweep makes of
//! Renovate's comments on one is src/renovate/sweep/lock_wait.rs's, tested there:
//! here Renovate says lock-age's refusal for age (FAKE/rest-N, its comments
//! on PR N). The sweep seals verdicts itself (src/renovate/sweep/seal.rs, tested
//! there), under the key its state dir holds: KEY, unless a test says
//! otherwise.
//!
//! The stand-ins note how they were run in FAKE/log; each job and notice is
//! a file of its own, its words \0-separated. A file in FAKE makes one fail
//! or answer otherwise.
//!
//! handing.rs is which PRs go to a job and which verdicts count, refreshes.rs
//! the lock file refreshes, passes.rs what a pass tells the owner and how
//! it fails, and paused.rs a repo the settings don't let move.

mod conary;
mod handing;
mod passes;
mod paused;
mod refreshes;
mod wakes;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use burrow_settings::pipeline::{Level, seed};
use serde_json::{Value, json};

fn sweep() -> &'static str {
    burrow_test::program!("burrow-renovate-sweep")
}
const REPO: &str = "sam/r";
const LOCK: &str = "Lock file maintenance (cargo)";
/// The sweep's key, in its state dir.
const KEY: &str = "abababababababababababababababababababababababababababababababab";

/// Shared stand-ins, installed by burrow_test and cached for the test binary.
fn bin() -> &'static Path {
    static BIN: OnceLock<tempfile::TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin = tempfile::tempdir().unwrap();
        for (name, text) in STAND_INS {
            let path = bin.path().join(name);
            burrow_test::executable(&path, format!("#!/bin/sh\n{text}"));
        }
        bin
    })
    .path()
}

const STAND_INS: [(&str, &str); 4] = [
    (
        // GitHub: the user's login (FAKE/user-fails to fail), a repo's
        // Renovate PRs (FAKE/prs-OWNER_REPO, or FAKE/prs for every repo),
        // PR N's comments (FAKE/comments-N), Renovate's comments as REST
        // has them (FAKE/rest-N) and PR N's timeline (FAKE/timeline-N, as
        // the pages --slurp gives them, or none; FAKE/timeline-fails has it
        // fail after printing them, as gh does when a page doesn't come). It refuses an edit when
        // FAKE/gh-refuses is there, and the first to read PR N's comments when FAKE/gh-blocks
        // says N waits for FAKE/gh-go.
        "gh",
        r#"if [ "$1" = api ]; then
  [ "$2 $3" = '-i -X' ] || exit 2
  method=$4 path=$5
  body='{}'
  [ "$6" != --input ] || body=$(cat)
  echo "gh $* body=$body" >>"$FAKE/api-log"
  if [ -e "$FAKE/once-502" ]; then rm "$FAKE/once-502"; printf 'HTTP/2.0 502 Bad Gateway\n\n{}'; exit 1; fi
  if [ "$method" = GET ]; then
    fullpath=$path
    path=${path%%\?*}
    case "$path" in
      user) [ ! -e "$FAKE/user-fails" ] || exit 1
        echo 'gh api user' >>"$FAKE/log"
        printf 'HTTP/2.0 200 OK\n\n{"login":"me"}'; exit 0 ;;
      */timeline) n=${path%/timeline}; file="$FAKE/timeline-${n##*/}" ;;
      */comments) echo "gh api GET $path" >>"$FAKE/log"
        n=${path%/comments}; file="$FAKE/rest-${n##*/}"; [ -e "$file" ] || exit 1 ;;
      *) exit 2 ;;
    esac
    page=1; case "$fullpath" in *\?page=*|*\&page=*) page=${fullpath##*page=} ;; esac
    if [ "$page" = 2 ] && [ -e "$FAKE/timeline-fails" ]; then exit 1; fi
    pages=$(cat "$file" 2>/dev/null || echo '[[]]')
    printf 'HTTP/2.0 200 OK\n'
    count=$(printf '%s' "$pages" | jq length)
    if [ "$page" -lt "$count" ] || { [ "$page" = 1 ] && [ -e "$FAKE/timeline-fails" ]; }; then
      printf 'Link: <https://api.github.com/%s?page=%s>; rel="next"\n' "$path" "$((page+1))"
    fi
    printf '\n'
    printf '%s' "$pages" | jq ".[$((page-1))] // []"
    exit 0
  fi
  case "$method" in
    POST) field=$(printf '%s' "$body" | jq -r 'if .labels then "labels[]=" + .labels[0] else "" end') ;;
    PATCH) field=$(printf '%s' "$body" | jq -r '"title=" + .title') ;;
    *) field= ;;
  esac
  echo "gh api -X $method $path${field:+ -f $field}" >>"$FAKE/log"
  [ ! -e "$FAKE/gh-refuses" ] || exit 1
  printf 'HTTP/2.0 200 OK\n\n{}'; exit 0
fi
echo "gh $*" >>"$FAKE/log"
case "$1 $2" in
  "pr list") [ ! -e "$FAKE/list-fails" ] && [ ! -e "$FAKE/list-fails-$(echo "$4" | tr / _)" ] || { echo []; exit 1; }; cat "$FAKE/prs-$(echo "$4" | tr / _)" 2>/dev/null || cat "$FAKE/prs" 2>/dev/null || echo [] ;;
  "pr view")
    if [ "$(cat "$FAKE/gh-blocks" 2>/dev/null)" = "$3" ] && mv "$FAKE/gh-blocks" "$FAKE/gh-blocked" 2>/dev/null; then
      while [ ! -e "$FAKE/gh-go" ]; do sleep 0.05; done
    fi
    cat "$FAKE/comments-$3" 2>/dev/null || echo '{"comments": []}' ;;
  "label create"|"pr edit") ;;
  *) echo "gh $*: not a stand-in answer" >&2; exit 1 ;;
esac
"#,
    ),
    (
        // A clone's origin, from DIR/.origin.
        "git",
        r#"[ "$1 $3 $4 $5" = "-C remote get-url origin" ] || exit 2
cat "$2/.origin"
"#,
    ),
    (
        // A job, kept whether or not it starts (FAKE/proj-fails), that
        // starts once FAKE/proj-blocks is gone, as id-N (the Nth to start),
        // the job its --key finds (FAKE/key-KEY, `/` as `+`) once it has;
        // with FAKE/proj-fails-after, it starts and then fails. FAKE/proj-held-lock
        // says it was handed the sweep's lock. ls says nothing on stderr,
        // which the sweep passes on: a descriptor that closes while it lists
        // them (one the shell had for a moment) is no failure of the
        // sweep's. A job's lifecycle is FAKE/life-ID, or done; with
        // FAKE/life-fails nothing can say.
        "proj",
        r#"case "$1" in
find) echo "proj find $2" >>"$FAKE/log"
  cat "$FAKE/key-$(printf %s "$2" | tr / +)" 2>/dev/null; exit 0 ;;
lifecycle) echo "proj lifecycle $2" >>"$FAKE/log"
  [ ! -e "$FAKE/life-fails" ] || exit 1
  cat "$FAKE/life-$2" 2>/dev/null || echo done; exit 0 ;;
esac
n=$(ls "$FAKE" | grep -c '^job-'); printf '%s\0' "$@" >"$FAKE/job-$n"
if ls -l /proc/$$/fd 2>/dev/null | grep -q 'sweep\.lock'; then : >"$FAKE/proj-held-lock"; fi
while [ -e "$FAKE/proj-blocks" ]; do sleep 0.05; done
[ ! -e "$FAKE/proj-fails" ] || exit 3
echo >>"$FAKE/ids"; id=id-$(wc -l <"$FAKE/ids")
key=; was=; for a; do [ "$was" != --key ] || key=$a; was=$a; done
[ -z "$key" ] || echo "$id" >"$FAKE/key-$(printf %s "$key" | tr / +)"
[ ! -e "$FAKE/proj-fails-after" ] || exit 3
echo "$id"
"#,
    ),
    (
        "notify",
        r#"n=$(ls "$FAKE" | grep -c '^notice-'); printf '%s\0' "$@" >"$FAKE/notice-$n"
[ ! -e "$FAKE/notify-fails" ] || exit 4
"#,
    ),
];

struct Machine {
    _dir: tempfile::TempDir,
    root: PathBuf,
    /// The machine's own App, as its name and its bot's login.
    app: Option<(&'static str, &'static str)>,
    /// Owners the sweep covers (`owners`), empty for any.
    owners: Vec<&'static str>,
    /// Renovate's own bot, as REST spells it, when it acts as an App.
    renovate: Option<&'static str>,
    /// The steward's repos.json, once there's one.
    steward: Option<PathBuf>,
    /// burrow-landing's record, once there's one.
    landing: Option<PathBuf>,
    /// The flow's configurations directory, once there's one.
    flow: Option<PathBuf>,
    /// burrow-settings' tracked file, once there's one.
    settings: Option<PathBuf>,
    /// Longest Renovate run in seconds (`renovateRun`).
    renovate_run: u64,
    /// Configured lock-file refresh timing bounds (`lockWait`).
    lock_wait: Value,
}

/// One sweep: what it exited with and said, the jobs it started and the
/// notices it sent (each its words), and what the stand-ins noted.
struct Pass {
    code: Option<i32>,
    out: String,
    err: String,
    jobs: Vec<Vec<String>>,
    notices: Vec<Vec<String>>,
    log: Vec<String>,
}

impl Pass {
    /// Each job's task.
    fn tasks(&self) -> Vec<&str> {
        self.jobs
            .iter()
            .map(|j| j.last().unwrap().as_str())
            .collect()
    }

    /// The one job's task.
    fn task(&self) -> &str {
        assert_eq!(self.jobs.len(), 1, "{:#?}", self.jobs);
        self.tasks()[0]
    }

    /// The projects jobs were started in.
    fn projects(&self) -> Vec<&str> {
        let mut p: Vec<&str> = self.jobs.iter().map(|j| j[j.len() - 2].as_str()).collect();
        p.sort();
        p
    }

    /// The notice on `what`: whether it's opened or closed, and its body.
    fn notice(&self, what: &str) -> (&str, &str) {
        let n: Vec<&Vec<String>> = self.notices.iter().filter(|n| n[1] == what).collect();
        assert_eq!(n.len(), 1, "{:#?}", self.notices);
        (n[0][0].as_str(), n[0].last().unwrap().as_str())
    }

    fn majors(&self) -> (&str, &str) {
        self.notice("majors")
    }

    /// Whether it read Renovate's comments on PR `n`.
    fn read_comments(&self, n: u64) -> bool {
        let read = format!("gh api GET repos/{REPO}/issues/{n}/comments");
        self.log.contains(&read)
    }

    /// What it asked GitHub to do to a PR's rebase label.
    fn asked(&self) -> Vec<&str> {
        self.log
            .iter()
            .filter_map(|l| l.strip_prefix("gh api -X "))
            .collect()
    }
}

/// Asking for PR `n` to be refreshed: Renovate's rebase label on it.
fn rebase(n: u64) -> Vec<String> {
    vec![format!(
        "POST repos/{REPO}/issues/{n}/labels -f labels[]=rebase"
    )]
}

/// Taking that request back.
fn unasked(n: u64) -> Vec<String> {
    vec![format!("DELETE repos/{REPO}/issues/{n}/labels/rebase")]
}

/// `p` with the rebase label on it: a request standing.
fn requested(mut p: Value) -> Value {
    p["labels"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "rebase"}));
    p
}

impl Machine {
    fn new() -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir(root.join("fake")).unwrap();
        fs::create_dir(root.join("projects")).unwrap();
        let m = Machine {
            _dir: dir,
            root,
            app: None,
            owners: Vec::new(),
            renovate: None,
            steward: None,
            landing: None,
            flow: None,
            settings: None,
            renovate_run: 7200,
            lock_wait: json!({
                "eventGap": 20,
                "pass": 3600,
                "asks": 3,
                "standing": 21600,
                "releases": 3,
                "releaseGap": 600,
            }),
        };
        m.project("r", "https://github.com/sam/r.git");
        fs::create_dir(m.path("state")).unwrap();
        fs::write(m.state("verdict.key"), KEY).unwrap();
        m
    }

    fn as_app() -> Machine {
        Machine {
            app: Some(("workers", "sam-workers")),
            renovate: Some("sam-workers[bot]"),
            ..Machine::new()
        }
    }

    /// The jobs as the machinery's App, Renovate as an App of its own.
    fn renovate_apart() -> Machine {
        Machine {
            renovate: Some("sam-renovate[bot]"),
            ..Machine::as_app()
        }
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.join(p)
    }

    /// Its state dir.
    fn state(&self, p: &str) -> PathBuf {
        self.path("state").join(p)
    }

    /// A clone in its projects of `origin`.
    fn project(&self, name: &str, origin: &str) {
        let dir = self.path("projects").join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(".origin"), format!("{origin}\n")).unwrap();
    }

    /// FAKE/NAME, which makes a stand-in fail or answer otherwise.
    fn set(&self, name: &str, text: &str) {
        fs::write(self.path("fake").join(name), text).unwrap();
    }

    fn unset(&self, name: &str) {
        let _ = fs::remove_file(self.path("fake").join(name));
    }

    /// Every repo's open Renovate PRs.
    fn prs(&self, prs: &[Value]) {
        self.set("prs", &Value::from(prs.to_vec()).to_string());
    }

    /// PR `n`'s comments.
    fn comments(&self, n: u64, comments: &[Value]) {
        self.set(
            &format!("comments-{n}"),
            &json!({ "comments": comments }).to_string(),
        );
    }

    /// The job's verdict `v` on PR `n`'s head for `base`, by `by`, sealed
    /// under its key.
    fn verdict(&self, n: u64, v: &str, base: &str, by: &str) -> Value {
        marked(by, &marker(n, v, base, &mac(n, v, base)))
    }

    /// The steward's repos.json, written `age` seconds ago: its repos,
    /// each with what it says of it besides `proofs` (who lands it).
    fn steward(&mut self, repos: &[(&str, Value)], age: u64, proofs: Value) {
        let mut listed = serde_json::Map::new();
        for (r, said) in repos {
            let mut entry = json!({"proofs": proofs});
            for (k, v) in said.as_object().unwrap() {
                entry[k] = v.clone();
            }
            listed.insert(r.to_string(), entry);
        }
        let path = self.path("repos.json");
        let at = now() - age;
        fs::write(&path, json!({"at": at, "repos": listed}).to_string()).unwrap();
        self.steward = Some(path);
    }

    /// The steward lands each of `repos`, as of now.
    fn landed(&mut self, repos: &[&str], proofs: Value) {
        let repos: Vec<_> = repos.iter().map(|r| (*r, lands("steward"))).collect();
        self.steward(&repos, 0, proofs);
    }

    /// GitHub OWNER/REPO names for the clones in `projects`.
    fn clone_repos(&self) -> Vec<String> {
        let mut repos = Vec::new();
        for entry in fs::read_dir(self.path("projects")).unwrap() {
            let Ok(origin) = fs::read_to_string(entry.unwrap().path().join(".origin")) else {
                continue;
            };
            let url = origin.trim();
            let repo = url
                .strip_prefix("https://github.com/")
                .or_else(|| url.strip_prefix("git@github.com:"))
                .unwrap_or(url);
            let repo = repo.strip_suffix(".git").unwrap_or(repo);
            if repo.contains('/') {
                repos.push(repo.to_string());
            }
        }
        repos.sort();
        repos.dedup();
        repos
    }

    fn config(&self) -> PathBuf {
        let b = bin();
        let app = self
            .app
            .map(|(name, bot)| json!({"name": name, "bot": bot}));
        // burrow-settings' tracked file: every clone allowed, unless a test
        // set one first.
        let settings = match &self.settings {
            Some(path) => path.clone(),
            None => {
                let path = self.path("settings.json");
                if !path.exists() {
                    let seeded = burrow_settings::Config {
                        overlay: self.path("overlay.json"),
                        pipeline: self.path("pipeline.json"),
                        allowed: self.clone_repos(),
                        ..Default::default()
                    };
                    fs::write(&path, serde_json::to_string(&seeded).unwrap()).unwrap();
                }
                path
            }
        };
        let mut config = json!({
            "name": "renovate-sweep", "state": self.path("state"), "projects": self.path("projects"),
            "owner": "Sam", "owners": self.owners, "settled": "review-settled", "steward": self.steward, "app": app,
            "renovate": self.renovate,
            "renovateRun": self.renovate_run, "lockWait": self.lock_wait,
            "held": ["hold", "needs-owner"],
            "pipeline": self.path("pipeline.json"),
            "settings": settings,
            "tools": {"gh": b.join("gh"), "git": b.join("git"), "proj": b.join("proj"),
                      "notify": b.join("notify")},
        });
        // burrow-landing's record and the flow's configurations, only where
        // a test gives them.
        if let Some(landing) = &self.landing {
            config["landing"] = json!(landing);
        }
        if let Some(flow) = &self.flow {
            config["flow"] = json!(flow);
        }
        // The pipeline at `jobs`, unless a test set it first.
        if !self.path("pipeline.json").exists() {
            seed(&self.path("pipeline.json"), Level::Jobs).unwrap();
        }
        let path = self.path("config.json");
        fs::write(&path, config.to_string()).unwrap();
        path
    }

    /// A sweep, of `words`.
    fn sweep(&self, words: &[&str]) -> Pass {
        let fake = self.path("fake");
        for e in fs::read_dir(&fake).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            if name == "log" || name.starts_with("job-") || name.starts_with("notice-") {
                fs::remove_file(fake.join(name)).unwrap();
            }
        }
        let out = Command::new(sweep())
            .arg(self.config())
            .args(words)
            .env("FAKE", &fake)
            .output()
            .unwrap();
        let said = |prefix: &str| {
            let mut files: Vec<(usize, Vec<String>)> = fs::read_dir(&fake)
                .unwrap()
                .filter_map(|e| {
                    let name = e.unwrap().file_name().into_string().unwrap();
                    let n = name.strip_prefix(prefix)?.parse().unwrap();
                    let text = fs::read_to_string(fake.join(&name)).unwrap();
                    let words = text.split_terminator('\0').map(str::to_string).collect();
                    Some((n, words))
                })
                .collect();
            files.sort();
            files.into_iter().map(|(_, w)| w).collect()
        };
        Pass {
            code: out.status.code(),
            out: String::from_utf8_lossy(&out.stdout).into_owned(),
            err: String::from_utf8_lossy(&out.stderr).into_owned(),
            jobs: said("job-"),
            notices: said("notice-"),
            log: fs::read_to_string(fake.join("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect(),
        }
    }

    /// A sweep of `words`, started.
    fn start(&self, words: &[&str]) -> Child {
        Command::new(sweep())
            .arg(self.config())
            .args(words)
            .env("FAKE", self.path("fake"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// A full sweep that went as it should, as the notices are concerned.
    fn pass(&self) -> Pass {
        let p = self.sweep(&[]);
        assert_eq!(p.code, Some(0), "{}", p.err);
        assert_eq!(p.err, "");
        p
    }

    /// What PR `n`'s key says it was handed over for.
    fn key(&self, n: u64, suffix: &str) -> String {
        fs::read_to_string(self.state(&format!("sam_r-{n}{suffix}"))).unwrap_or_default()
    }

    fn keep(&self, n: u64, suffix: &str, text: &str) {
        fs::create_dir_all(self.path("state")).unwrap();
        fs::write(self.state(&format!("sam_r-{n}{suffix}")), text).unwrap();
    }

    /// The sweep's last request for PR `n` made `seconds` ago (its first
    /// `keep` words kept).
    fn since(&self, n: u64, seconds: u64, suffix: &str, keep: usize) {
        let was = self.key(n, suffix);
        let mut words: Vec<String> = was
            .split_whitespace()
            .take(keep)
            .map(str::to_string)
            .collect();
        words.push((now() - seconds).to_string());
        self.keep(n, suffix, &format!("{}\n", words.join(" ")));
    }

    fn asked_ago(&self, n: u64, seconds: u64) {
        self.since(n, seconds, "", 4);
    }

    /// The sweep's last taking back of PR `n`'s request, `seconds` ago.
    fn released(&self, n: u64, seconds: u64) {
        self.since(n, seconds, ".released", 2);
    }

    /// A lock file refresh lock-age refused for age only, till `ripe`, as
    /// Renovate (`by`) says on it; under `title`.
    fn refresh(&self, n: u64, ripe: u64, by: &str, title: &str) -> Value {
        self.set(
            &format!("rest-{n}"),
            &json!([[{"user": {"login": by}, "body": refusal(ripe)}]]).to_string(),
        );
        refresh(n, title)
    }
}

/// Renovate's comment on a lock file refresh lock-age refused for age
/// only, till `ripe`, as lock-age words it.
fn refusal(ripe: u64) -> String {
    let at = jiff::Timestamp::from_second(ripe as i64)
        .unwrap()
        .strftime("%Y-%m-%dT%H:%M:%SZ");
    format!(
        "### ⚠️ Artifact update problem\n\nRenovate failed to update an artifact related to this branch.\n\n\
         ##### File name: undefined\n\n```\nCommand failed: /nix/store/x-lock-age/bin/lock-age main\n\
         lock-age: Cargo.lock: c 0.4.1 is too new, took 0.4.0\n\
         lock-age: nothing in the refresh is old enough until {at}\n\n```\n\n"
    )
}

/// A lock file refresh whose one red check is Renovate's artifacts.
fn refresh(n: u64, title: &str) -> Value {
    let mut p = pr_with(n, &[], "SUCCESS");
    p["title"] = title.into();
    p["headRefName"] = "renovate/cargo-lock-file-maintenance".into();
    p["statusCheckRollup"].as_array_mut().unwrap().push(json!({
        "__typename": "StatusContext", "context": "renovate/artifacts", "state": "FAILURE",
        "startedAt": "2099-01-01T00:00:00Z",
    }));
    p
}

/// What the steward says of a repo it lands by `who` (null: its record
/// couldn't be read).
fn lands(who: &str) -> Value {
    json!({ "lands": if who.is_empty() { Value::Null } else { who.into() } })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn sha(n: u64) -> String {
    format!("{n:040x}")
}

fn pr(n: u64) -> Value {
    pr_with(n, &["major"], "SUCCESS")
}

fn red(n: u64) -> Value {
    pr_with(n, &[], "FAILURE")
}

fn pr_with(n: u64, labels: &[&str], conclusion: &str) -> Value {
    let labels: Vec<Value> = labels.iter().map(|l| json!({ "name": l })).collect();
    json!({
        "number": n, "title": format!("Update foo{n} to v2"), "headRefName": format!("renovate/foo{n}-2.x"),
        "headRefOid": sha(n), "baseRefName": "main", "labels": labels, "createdAt": "2099-01-01T00:00:00Z",
        "statusCheckRollup": [{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": conclusion}],
    })
}

/// PR `n` with these check runs: (status, conclusion) each.
fn ci(n: u64, runs: &[(&str, &str)]) -> Value {
    let mut p = pr(n);
    p["statusCheckRollup"] = runs
        .iter()
        .enumerate()
        .map(|(i, (s, c))| {
            json!({"__typename": "CheckRun", "name": format!("ci{i}"), "status": s, "conclusion": c})
        })
        .collect();
    p
}

/// `p` with its checks finished at `t`.
fn at(mut p: Value, t: &str) -> Value {
    for c in p["statusCheckRollup"].as_array_mut().unwrap() {
        c["completedAt"] = t.into();
    }
    p
}

/// `p` with `check` on its head too.
fn with(mut p: Value, check: Value) -> Value {
    p["statusCheckRollup"].as_array_mut().unwrap().push(check);
    p
}

fn marker(n: u64, v: &str, base: &str, mac: &str) -> String {
    format!("<!-- major-verdict: {v} {} on {base} {mac} -->", sha(n))
}

/// Verdict `v`'s seal on PR `n`'s head for `base`, under KEY: Conary's
/// seal, which src/renovate/sweep/seal.rs pins to seal.py's.
fn mac(n: u64, v: &str, base: &str) -> String {
    conary_github::flow::SealKey::from_hex(KEY).unwrap().seal(
        REPO,
        n,
        "major-verdict",
        v,
        &sha(n),
        base,
    )
}

fn marked(by: &str, marker: &str) -> Value {
    json!({"author": {"login": by}, "body": format!("Read it.\n{marker}")})
}
