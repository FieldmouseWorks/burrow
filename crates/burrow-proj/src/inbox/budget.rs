//! Inbox integration for durable half-budget warnings and cap handoff reports.
//!
//! Warnings publish promptly on the issue even while a turn is still running
//! (on the day the job starts). On a cap, all unposted turn answers publish
//! first (advancing `answered` only after each post succeeds), followed by one
//! linked planning-bug issue and one cap summary comment on the source issue.
//! Reporting never retires outstanding work, never clears scratch, and never
//! revives or replaces the capped worker.

use super::Pass;
use crate::job::Job;

impl Pass<'_> {
    /// Deliver any pending half-budget warning or cap report for an inbox job.
    /// Returns `true` when all pending reports are delivered, `false` when a
    /// write failed (already booked for retry via `self.miss(repo)`).
    pub(super) fn deliver_budget_reports(&mut self, repo: &str, n: &str, job: &Job) -> bool {
        // Also evaluate live usage on the fly in case a running/ended job
        // crossed half its ceiling before a warning file was flushed.
        let snap = crate::budget::snapshot_job(job);
        let turn = job.turns().unwrap_or_else(|| "1".to_owned());
        let _ = crate::budget::record_warning_if_needed(job, &turn, &snap);

        if crate::budget::load_warning(job).is_none() && crate::budget::load_cap(job).is_none() {
            return true;
        }
        match crate::budget::report::deliver_for_issue(self.cfg, job, repo, n) {
            Ok(true) => true,
            Ok(false) => {
                self.miss(repo);
                false
            }
            Err(e) => {
                eprintln!("proj-inbox: budget report for {}: {e}", job.id);
                self.retry(repo);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use serde_json::{Value, json};

    use super::*;
    use crate::budget::{BudgetBreach, BudgetDimension, record_cap, report, snapshot_job};
    use crate::config::Config;
    use crate::config::tests::example;
    use crate::inbox::record::files::{self, File};

    fn setup_inbox_fixture(dir: &std::path::Path) -> (Config, std::path::PathBuf) {
        let mut v = example();
        v["jobs"] = dir.join("jobs").to_str().unwrap().into();
        v["projects"] = dir.join("projects").to_str().unwrap().into();
        v["scratch"] = dir.join("scratch").to_str().unwrap().into();
        v["hostState"] = dir.join("host-state").to_str().unwrap().into();
        v["inbox"]["state"] = dir.join("inbox-state").to_str().unwrap().into();
        let ctl = dir.join("systemctl");
        burrow_test::executable(
            &ctl,
            "#!/bin/sh\ncase \"$*\" in *is-active*) exit 3 ;; *LoadState*) echo not-found ;; *ActiveState*) echo inactive ;; esac\n",
        );
        v["tools"]["systemctl"] = ctl.to_str().unwrap().into();
        v["tools"]["systemdRun"] = "true".into();
        let gh_state = dir.join("gh-state");
        fs::create_dir_all(&gh_state).unwrap();
        fs::write(gh_state.join("comments.json"), "[]").unwrap();
        fs::write(gh_state.join("issues.json"), "[]").unwrap();
        fs::write(gh_state.join("next_issue"), "200").unwrap();
        let gh = dir.join("fake-gh");
        burrow_test::executable(
            &gh,
            format!(
                r#"#!/bin/sh
set -eu
STATE="{}"
method="GET"
path=""
body=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    api) shift ;;
    -i|--paginate|--slurp) shift ;;
    -X|--method) method="$2"; shift 2 ;;
    --input) body=$(cat); shift 2 ;;
    -H) shift 2 ;;
    -*) shift ;;
    *) if [ -z "$path" ]; then path="$1"; fi; shift ;;
  esac
done
case "$method:$path" in
  GET:repos/*/issues/*/comments*)
    printf 'HTTP/2.0 200 OK\r\n\r\n'
    cat "$STATE/comments.json"
    ;;
  POST:repos/*/issues/*/comments)
    if [ -e "$STATE/fail" ]; then
      printf 'HTTP/2.0 500 Internal Server Error\r\n\r\n{{"message":"boom"}}'
      exit 1
    fi
    jq --argjson new "$body" '. + [{{id: (length + 1), body: $new.body}}]' "$STATE/comments.json" > "$STATE/comments.tmp" && mv "$STATE/comments.tmp" "$STATE/comments.json"
    printf 'HTTP/2.0 201 Created\r\n\r\n{{"id": 1}}'
    ;;
  GET:repos/*/issues\?*)
    printf 'HTTP/2.0 200 OK\r\n\r\n'
    cat "$STATE/issues.json"
    ;;
  POST:repos/*/issues)
    if [ -e "$STATE/fail" ]; then
      printf 'HTTP/2.0 500 Internal Server Error\r\n\r\n{{"message":"boom"}}'
      exit 1
    fi
    num=$(cat "$STATE/next_issue")
    echo $((num + 1)) > "$STATE/next_issue"
    jq --argjson num "$num" --argjson new "$body" '. + [{{number: $num, title: $new.title, body: $new.body, html_url: ("https://github.com/sam/web/issues/" + ($num|tostring))}}]' "$STATE/issues.json" > "$STATE/issues.tmp" && mv "$STATE/issues.tmp" "$STATE/issues.json"
    printf 'HTTP/2.0 201 Created\r\n\r\n{{"number": %s, "html_url": "https://github.com/sam/web/issues/%s"}}' "$num" "$num"
    ;;
  *)
    printf 'HTTP/2.0 404 Not Found\r\n\r\n{{}}'
    exit 1
    ;;
esac
"#,
                gh_state.display()
            ),
        );
        v["tools"]["gh"] = gh.to_str().unwrap().into();
        let cfg: Config = serde_json::from_value(v).unwrap();
        fs::create_dir_all(&cfg.jobs).unwrap();
        fs::create_dir_all(&cfg.inbox.as_ref().unwrap().state).unwrap();
        (cfg, gh_state)
    }

    fn seed_capped_inbox_job<'a>(
        cfg: &'a Config,
        job_id: &'a str,
    ) -> (Job<'a>, std::path::PathBuf) {
        let inbox = cfg.inbox.as_ref().unwrap();
        let job = Job::new(cfg, job_id);
        fs::create_dir_all(&job.dir).unwrap();
        fs::write(job.path("turns"), "2\n").unwrap();
        fs::write(job.prompt("1"), "Original inbox task for #60.\n").unwrap();
        fs::write(job.turn("1", "result"), "Turn 1 partial findings.\n").unwrap();
        fs::write(
            job.turn("1", "jsonl"),
            "{\"type\":\"result\",\"result\":\"Turn 1 partial findings.\"}\n",
        )
        .unwrap();
        fs::write(job.turn("1", "outcome"), "done\n").unwrap();
        fs::write(job.turn("1", "engine"), "claude\n").unwrap();
        fs::write(job.turn("1", "started"), format!("{}\n", crate::now())).unwrap();
        fs::write(job.turn("2", "outcome"), "budget cap exceeded\n").unwrap();
        fs::write(job.path("link"), "https://github.com/sam/web/issues/60\n").unwrap();

        let d = inbox.state.join("sam_web-60");
        fs::create_dir_all(&d).unwrap();
        files::mark(&d, File::Job).write(job_id).unwrap();
        files::mark(&d, File::Issue).write("sam/web#60").unwrap();
        files::mark(&d, File::Answered).write("0").unwrap();
        files::mark(&d, File::Seen).write("1").unwrap();

        let snap = snapshot_job(&job);
        record_cap(
            &job,
            "2",
            &snap,
            BudgetBreach {
                dimensions: vec![BudgetDimension::TurnCost],
                summary: "turn cost $3.50 >= ceiling $3.00".into(),
            },
        )
        .unwrap();
        (job, d)
    }

    #[test]
    fn inbox_jobs_preserves_answer_watermark_on_failure_and_never_revives_capped_job() {
        let tmp = tempfile::tempdir().unwrap();
        let (cfg, gh_state) = setup_inbox_fixture(tmp.path());
        let inbox = cfg.inbox.as_ref().unwrap();
        let job_id = "inbox-capped-job";
        let (job, d) = seed_capped_inbox_job(&cfg, job_id);

        let open = vec![json!({
            "number": 60,
            "state": "open",
            "title": "Oversize task",
            "body": "Please do everything.",
            "html_url": "https://github.com/sam/web/issues/60",
            "labels": [{"name": "claude"}],
            "user": burrow_github::fake::actor("sam")
        })];

        let run_pass = || {
            let mut pass = Pass {
                cfg: &cfg,
                inbox,
                project: BTreeMap::from([("sam/web".to_owned(), "web".to_owned())]),
                wake: BTreeMap::new(),
                unreached: Vec::new(),
                looked: Vec::new(),
                observe: false,
                scope: None,
                drain_at: None,
                skipped: Vec::new(),
                closing_prs: BTreeMap::new(),
            };
            pass.jobs("sam/web", "web", &open).unwrap();
            pass.unreached
        };

        // Pass 1: GitHub POST fails -> answered watermark MUST remain 0.
        fs::write(gh_state.join("fail"), "1").unwrap();
        let unreached = run_pass();
        assert!(
            !unreached.is_empty(),
            "failed write should mark repo for retry"
        );
        assert_eq!(
            files::answered(&d).as_deref(),
            Some("0"),
            "watermark must not advance on failed post"
        );
        assert_eq!(job.turns().as_deref(), Some("2"));

        // Pass 2 & 3: GitHub recovers -> posts turn 1 answer once, advances watermark
        // to 1, posts one planning-bug and one cap comment, and never revives the job.
        fs::remove_file(gh_state.join("fail")).unwrap();
        let _ = run_pass();
        let _ = run_pass();

        assert_eq!(
            files::answered(&d).as_deref(),
            Some("2"),
            "watermark must advance past turn 1's posted answer and turn 2's settled outcome"
        );
        assert_eq!(
            job.turns().as_deref(),
            Some("2"),
            "capped job must never start turn 3"
        );
        let comments: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(gh_state.join("comments.json")).unwrap())
                .unwrap();
        let issues: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(gh_state.join("issues.json")).unwrap())
                .unwrap();
        let answer_posts = comments
            .iter()
            .filter(|c| {
                c["body"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Turn 1 partial findings.")
            })
            .count();
        let cap_posts = comments
            .iter()
            .filter(|c| {
                c["body"]
                    .as_str()
                    .unwrap_or("")
                    .contains(&report::cap_comment_marker(job_id))
            })
            .count();
        assert_eq!(answer_posts, 1, "turn 1 answer posted once: {comments:?}");
        assert_eq!(cap_posts, 1, "cap notice posted once: {comments:?}");
        assert_eq!(issues.len(), 1, "planning bug filed once: {issues:?}");
    }
}
