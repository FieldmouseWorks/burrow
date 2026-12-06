use burrow_github::fake::{Fake, ok};
use serde_json::{Value, json};

use std::fs;

use burrow_github::door::MAX_COMMENT;

use super::{Done, MAX_QUESTIONS, pass};
use crate::query::Query;
use crate::{Config, Journal, Tools};

fn config() -> Config {
    Config {
        jobs: None,
        projects: None,
        machinery: None,
        repo: "sam/box".into(),
        label: "probe".into(),
        authors: vec![burrow_github::fake::author("Sam")],
        host: "box".into(),
        user: "dev".into(),
        journal: Journal {
            units: vec![],
            user_units: vec![],
        },
        state_dir: "/var/lib/burrow".into(),
        system_repo: None,
        settings: None,
        proj: None,
        tools: Tools {
            git: "git".into(),
            journalctl: "/bin/journalctl".into(),
            systemctl: "/bin/systemctl".into(),
        },
    }
}

fn issue(n: u64, login: &str, title: &str, body: Value) -> Value {
    json!({ "number": n, "user": burrow_github::fake::actor(login), "title": title, "body": body })
}

/// GitHub's word on who wrote an issue: `opener`, then each edit's editor
/// and each title change's actor (null for one GitHub doesn't name).
fn writers(opener: &str, title: &str, body: Value, editors: &[Value], renamers: &[Value]) -> Value {
    let edits: Vec<Value> = editors
        .iter()
        .map(|e| json!({ "editor": if e.is_null() { Value::Null } else { json!(burrow_github::fake::actor(e.as_str().unwrap())) }, "deletedBy": null }))
        .collect();
    let renames: Vec<Value> = renamers
        .iter()
        .map(|a| json!({ "actor": if a.is_null() { Value::Null } else { json!(burrow_github::fake::actor(a.as_str().unwrap())) } }))
        .collect();
    json!({ "data": { "repository": { "issue": {
        "author": burrow_github::fake::actor(opener),
        "title": title,
        "body": body,
        "userContentEdits": { "totalCount": edits.len(), "nodes": edits },
        "timelineItems": { "totalCount": renames.len(), "nodes": renames },
    } } } })
}

/// GitHub's word on each of `issues` an author opened, in order: nobody
/// else wrote any of it.
fn unedited(gh: &mut Fake, issues: &Value) {
    let said: Vec<_> = issues
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| {
            i.get("pull_request").is_none()
                && i["user"]["login"]
                    .as_str()
                    .unwrap()
                    .eq_ignore_ascii_case("sam")
        })
        .map(|i| {
            ok(
                200,
                writers(
                    "sam",
                    i["title"].as_str().unwrap(),
                    i["body"].clone(),
                    &[],
                    &[],
                ),
                &[],
            )
        })
        .collect();
    if !said.is_empty() {
        gh.on("POST", "graphql", said);
    }
}

fn github(private: bool, issues: Value) -> Fake {
    let mut gh = Fake::default();
    unedited(&mut gh, &issues);
    gh.on("GET", "repos/sam/box/issues", vec![ok(200, issues, &[])])
        .on(
            "GET",
            "repos/sam/box",
            vec![ok(200, json!({ "private": private }), &[])],
        )
        .on(
            "POST",
            "repos/sam/box/issues/",
            vec![ok(201, json!({}), &[])],
        )
        .on(
            "PATCH",
            "repos/sam/box/issues/",
            vec![ok(200, json!({}), &[])],
        );
    gh
}

/// Each question's answer: its own words, and a secret beside them.
fn answer(q: &Query) -> Result<String, String> {
    Ok(format!("{q} says hi with gh{}_{}\n", "p", "Zz9".repeat(12)))
}

/// The comments posted.
fn comments(gh: &Fake) -> Vec<&burrow_github::fake::Asked> {
    gh.asked("POST")
        .into_iter()
        .filter(|a| a.1.starts_with("repos/"))
        .collect()
}

fn bodies(gh: &Fake) -> Vec<String> {
    comments(gh)
        .iter()
        .map(|a| a.2.as_ref().unwrap()["body"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn an_authors_issue_is_answered_scrubbed_then_closed() {
    let mut gh = github(
        true,
        json!([issue(
            7,
            "sam",
            "probe",
            json!("memory\n\n`journal box-update -1h now`\nfrobnicate\n")
        )]),
    );
    let done = pass(&mut gh, &config(), &mut answer, "2026-11-01 14:00:00Z").unwrap();
    assert_eq!(
        done,
        Done {
            answered: vec![7],
            refused: vec![]
        }
    );
    let posts = comments(&gh);
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1, "repos/sam/box/issues/7/comments");
    let body = &bodies(&gh)[0];
    assert!(
        body.starts_with("<!-- burrow-probe -->\nThe probe on box, at 2026-11-01 14:00:00Z:\n"),
        "{body}"
    );
    assert!(
        body.contains("**`memory`**\n\n```text\nmemory says hi with [redacted]\n```"),
        "{body}"
    );
    assert!(
        body.contains("**`journal box-update.service -1h now`**"),
        "{body}"
    );
    assert!(
        body.contains("**`frobnicate`**: \"frobnicate\" isn't a question"),
        "{body}"
    );
    assert!(!body.contains(&format!("gh{}_", "p")), "{body}");
    // The close comes after the comment, as done.
    let patch = gh.asked("PATCH");
    assert_eq!(patch[0].1, "repos/sam/box/issues/7");
    assert_eq!(
        patch[0].2.as_ref().unwrap(),
        &json!({ "state": "closed", "state_reason": "completed" })
    );
    let order: Vec<&str> = gh.asked.iter().map(|a| a.1.as_str()).collect();
    assert_eq!(
        order,
        [
            "repos/sam/box",
            "repos/sam/box/issues?state=open&labels=probe&sort=created&direction=asc&per_page=100",
            "graphql",
            "repos/sam/box/issues/7/comments",
            "repos/sam/box/issues/7"
        ]
    );
}

#[test]
fn anyone_elses_issue_runs_nothing() {
    let mut gh = github(
        true,
        json!([issue(
            8,
            "mallory",
            "probe",
            json!("journal box-update -1h now")
        )]),
    );
    let mut ran = 0;
    let done = pass(
        &mut gh,
        &config(),
        &mut |_| {
            ran += 1;
            Ok(String::new())
        },
        "now",
    )
    .unwrap();
    assert_eq!(ran, 0);
    assert_eq!(
        done,
        Done {
            answered: vec![],
            refused: vec![8]
        }
    );
    assert!(gh.asked.iter().all(|a| a.1 != "graphql"));
    assert_eq!(
        bodies(&gh),
        ["<!-- burrow-probe -->\nOnly Sam can ask this machine's probe, so nothing was run."]
    );
    assert_eq!(
        gh.asked("PATCH")[0].2.as_ref().unwrap()["state_reason"],
        "not_planned"
    );
}

#[test]
fn a_repo_that_isnt_private_gets_nothing() {
    let mut gh = github(false, json!([issue(9, "sam", "memory", json!(null))]));
    let mut ran = 0;
    let e = pass(
        &mut gh,
        &config(),
        &mut |_| {
            ran += 1;
            Ok(String::new())
        },
        "now",
    )
    .unwrap_err();
    assert!(e.why.contains("isn't private"), "{e}");
    assert_eq!(ran, 0);
    assert!(gh.asked("POST").is_empty() && gh.asked("PATCH").is_empty());
    // Nor one GitHub says nothing about.
    let mut gh = Fake::default();
    gh.on("GET", "repos/sam/box", vec![ok(200, json!({}), &[])]);
    assert!(pass(&mut gh, &config(), &mut answer, "now").is_err());
}

#[test]
fn a_comment_that_fails_leaves_the_issue_open() {
    let mut gh = Fake::default();
    let issues = json!([
        issue(3, "sam", "memory", json!(null)),
        issue(4, "sam", "queue", json!(null))
    ]);
    unedited(&mut gh, &issues);
    gh.on("GET", "repos/sam/box/issues", vec![ok(200, issues, &[])])
        .on(
            "GET",
            "repos/sam/box",
            vec![ok(200, json!({ "private": true }), &[])],
        )
        .on(
            "POST",
            "repos/sam/box/issues/3/",
            vec![ok(422, json!({ "message": "no" }), &[])],
        )
        .on(
            "POST",
            "repos/sam/box/issues/4/",
            vec![ok(201, json!({}), &[])],
        )
        .on(
            "PATCH",
            "repos/sam/box/issues/",
            vec![ok(200, json!({}), &[])],
        );
    let e = pass(&mut gh, &config(), &mut answer, "now").unwrap_err();
    assert!(e.why.contains("#3"), "{e}");
    let closed: Vec<&str> = gh.asked("PATCH").iter().map(|a| a.1.as_str()).collect();
    assert_eq!(closed, ["repos/sam/box/issues/4"]);
}

#[test]
fn pull_requests_and_every_page() {
    let mut gh = Fake::default();
    gh.on(
        "GET",
        "repos/sam/box/issues?",
        vec![ok(
            200,
            json!([{ "number": 1, "pull_request": {}, "user": burrow_github::fake::actor("sam") }]),
            &[(
                "Link",
                "<https://api.github.com/repos/sam/box/issues/page2>; rel=\"next\"",
            )],
        )],
    )
    .on(
        "GET",
        "repos/sam/box/issues/page2",
        vec![ok(200, json!([issue(2, "sam", "units", json!(""))]), &[])],
    )
    .on(
        "POST",
        "graphql",
        vec![ok(200, writers("sam", "units", json!(""), &[], &[]), &[])],
    )
    .on(
        "GET",
        "repos/sam/box",
        vec![ok(200, json!({ "private": true }), &[])],
    )
    .on(
        "POST",
        "repos/sam/box/issues/",
        vec![ok(201, json!({}), &[])],
    )
    .on(
        "PATCH",
        "repos/sam/box/issues/",
        vec![ok(200, json!({}), &[])],
    );
    let done = pass(&mut gh, &config(), &mut answer, "now").unwrap();
    assert_eq!(done.answered, [2]);
    let listed = &gh.asked("GET")[1].1;
    assert_eq!(
        listed,
        "repos/sam/box/issues?state=open&labels=probe&sort=created&direction=asc&per_page=100"
    );
}

#[test]
fn past_the_limit_the_rest_are_named_not_run() {
    let many = ["memory"; MAX_QUESTIONS + 2].join("\n");
    let mut gh = github(true, json!([issue(5, "sam", "x", json!(many))]));
    let mut ran = 0;
    pass(
        &mut gh,
        &config(),
        &mut |_| {
            ran += 1;
            Ok(String::new())
        },
        "now",
    )
    .unwrap();
    assert_eq!(ran, MAX_QUESTIONS);
    assert!(bodies(&gh)[0].contains("ask the other 2 in another issue"));
}

#[test]
fn an_answer_too_big_for_a_comment_keeps_its_newest_lines() {
    let mut gh = github(
        true,
        json!([issue(6, "sam", "x", json!("journal box-update -1d now"))]),
    );
    let big = (0..20_000)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    pass(&mut gh, &config(), &mut |_| Ok(big.clone()), "now").unwrap();
    let body = &bodies(&gh)[0];
    assert!(body.len() < 65_536, "{}", body.len());
    assert!(
        body.contains("earlier lines cut") && body.contains("line 19999\n```"),
        "{}",
        &body[..300]
    );
    // And backticks in an answer can't end its block.
    let mut gh = github(true, json!([issue(6, "sam", "x", json!("memory"))]));
    pass(&mut gh, &config(), &mut |_| Ok("a ```` b".into()), "now").unwrap();
    assert!(bodies(&gh)[0].contains("`````text\na ```` b\n`````"));
}

/// An author's issue that someone else changed, or that GitHub can't say
/// who changed, runs nothing; one only authors changed runs what it says
/// now, whatever the list said.
#[test]
#[expect(clippy::too_many_lines, reason = "legacy test")]
fn what_runs_is_text_only_authors_wrote() {
    let refused = |said: Value| {
        let mut gh = Fake::default();
        gh.on(
            "GET",
            "repos/sam/box/issues",
            vec![ok(
                200,
                json!([issue(4, "sam", "probe", json!("memory"))]),
                &[],
            )],
        )
        .on(
            "GET",
            "repos/sam/box",
            vec![ok(200, json!({ "private": true }), &[])],
        )
        .on("POST", "graphql", vec![ok(200, said, &[])])
        .on(
            "POST",
            "repos/sam/box/issues/",
            vec![ok(201, json!({}), &[])],
        )
        .on(
            "PATCH",
            "repos/sam/box/issues/",
            vec![ok(200, json!({}), &[])],
        );
        let mut ran = 0;
        let done = pass(
            &mut gh,
            &config(),
            &mut |_| {
                ran += 1;
                Ok(String::new())
            },
            "now",
        )
        .unwrap();
        (
            ran,
            done,
            bodies(&gh),
            gh.asked("PATCH")[0].2.clone().unwrap(),
        )
    };
    let body = json!("journal box-update -1h now");
    let mut too_many = writers("sam", "probe", body.clone(), &[json!("sam")], &[]);
    too_many["data"]["repository"]["issue"]["userContentEdits"]["totalCount"] = json!(101);
    let mut deleted = writers("sam", "probe", body.clone(), &[json!("sam")], &[]);
    deleted["data"]["repository"]["issue"]["userContentEdits"]["nodes"][0]["deletedBy"] =
        json!(burrow_github::fake::actor("mallory"));
    for said in [
        // Its body, edited by someone else, before a first pass or after a reopen.
        writers(
            "sam",
            "probe",
            body.clone(),
            &[json!("sam"), json!("mallory")],
            &[],
        ),
        // By someone GitHub doesn't name.
        writers("sam", "probe", body.clone(), &[Value::Null], &[]),
        // Its title, renamed by someone else (the title asks when the body is empty).
        writers("sam", "memory", json!(""), &[], &[json!("mallory")]),
        writers("sam", "memory", json!(""), &[], &[Value::Null]),
        // More edits than one read holds, and one whose record someone else deleted.
        too_many,
        deleted,
        // Opened, GitHub says now, by someone else.
        writers("mallory", "probe", body.clone(), &[], &[]),
    ] {
        let (ran, done, bodies, closed) = refused(said.clone());
        assert_eq!(ran, 0, "{said}");
        assert_eq!(done.refused, [4], "{said}");
        assert!(
            bodies[0].contains("written or changed by someone other than Sam"),
            "{}",
            bodies[0]
        );
        assert_eq!(closed["state_reason"], "not_planned");
    }
    // Only authors changed it: what runs is what GitHub says now, not the list.
    let mut asked = Vec::new();
    let mut gh = Fake::default();
    gh.on(
        "GET",
        "repos/sam/box/issues",
        vec![ok(
            200,
            json!([issue(4, "sam", "probe", json!("memory"))]),
            &[],
        )],
    )
    .on(
        "GET",
        "repos/sam/box",
        vec![ok(200, json!({ "private": true }), &[])],
    )
    .on(
        "POST",
        "graphql",
        vec![ok(
            200,
            writers(
                "sam",
                "probe",
                json!("units"),
                &[json!("Sam"), json!("sam")],
                &[json!("sam")],
            ),
            &[],
        )],
    )
    .on(
        "POST",
        "repos/sam/box/issues/",
        vec![ok(201, json!({}), &[])],
    )
    .on(
        "PATCH",
        "repos/sam/box/issues/",
        vec![ok(200, json!({}), &[])],
    );
    let done = pass(
        &mut gh,
        &config(),
        &mut |q| {
            asked.push(q.to_string());
            Ok(String::new())
        },
        "now",
    )
    .unwrap();
    assert_eq!(done.answered, [4]);
    assert_eq!(asked, ["units"]);
    let graphql = &gh.asked("POST")[0];
    assert_eq!(graphql.1, "graphql");
    assert_eq!(
        graphql.2.as_ref().unwrap()["variables"],
        json!({ "owner": "sam", "name": "box", "n": 4 })
    );
}

/// A key cut by a journal's line limit, its END kept and its BEGIN not, or
/// by a comment's share, goes whole either way.
#[test]
fn a_key_cut_short_is_hidden_all_the_same() {
    let payload = "MIIEowIBAAKCAQEAwhatever0123456789";
    let end = format!("-----END RSA {} KEY-----", "PRIVATE");
    // The journal's tail: the payload and END, no BEGIN.
    let tail = format!("unit, a span: its last 400 lines\n{payload}\n{payload}\n{end}\nafter\n");
    let mut gh = github(
        true,
        json!([issue(6, "sam", "x", json!("journal box-update -1d now"))]),
    );
    pass(&mut gh, &config(), &mut |_| Ok(tail.clone()), "now").unwrap();
    let body = &bodies(&gh)[0];
    assert!(
        !body.contains(payload) && body.contains("[redacted private key]\nafter"),
        "{body}"
    );
    // A whole key in an answer too big for its share: the cut keeps the
    // newest lines, the END and the payload's end, and none of it shows.
    let begin = format!("-----BEGIN RSA {} KEY-----", "PRIVATE");
    let mut big: Vec<String> = vec![begin];
    big.extend((0..20_000).map(|i| format!("{payload}{i}")));
    big.push(end.clone());
    big.push("after".into());
    let big = big.join("\n");
    let mut gh = github(
        true,
        json!([issue(6, "sam", "x", json!("journal box-update -1d now"))]),
    );
    pass(&mut gh, &config(), &mut |_| Ok(big.clone()), "now").unwrap();
    let body = &bodies(&gh)[0];
    assert!(
        !body.contains(payload) && !body.contains(&end),
        "{}",
        &body[..300]
    );
    // Hidden as the answer it is, before the cut: the rest of the comment
    // stays, where a key cut first and hidden after takes all before it.
    assert!(
        body.starts_with("<!-- burrow-probe -->\nThe probe on box")
            && body.contains("[redacted private key]\nafter\n```"),
        "{}",
        &body[..300]
    );
}

/// However long what an issue asks, the comment fits in one: an echoed
/// question and why it isn't one are clipped, and whatever's left is cut.
#[test]
fn a_comment_always_fits() {
    let long = "x".repeat(40_000);
    let mut gh = github(true, json!([issue(6, "sam", "x", json!(long))]));
    pass(&mut gh, &config(), &mut answer, "now").unwrap();
    let body = &bodies(&gh)[0];
    assert!(body.len() < 2_000, "{}", body.len());
    assert!(body.contains("more characters)"), "{body}");
    // Fences count toward pagination too; no outer cut can eat answers.
    let ticks = "`".repeat(4_500);
    let many = ["memory"; MAX_QUESTIONS].join("\n");
    let mut gh = github(true, json!([issue(6, "sam", "x", json!(many))]));
    pass(&mut gh, &config(), &mut |_| Ok(ticks.clone()), "now").unwrap();
    let pages = bodies(&gh);
    assert!(pages.len() > 1);
    assert!(pages.iter().all(|b| b.len() <= MAX_COMMENT));
    assert_eq!(
        pages
            .iter()
            .flat_map(|b| b.lines())
            .filter(|l| *l == ticks)
            .count(),
        MAX_QUESTIONS
    );
    assert!(!pages.iter().any(|b| b.contains("cut here")));
}

#[test]
fn machinery_can_read_deployed_but_other_apps_cannot() {
    for allowed in [false, true] {
        let login = "workers[bot]";
        let mut cfg = config();
        cfg.machinery = allowed.then(|| burrow_github::fake::author(login));
        let mut gh = github(true, json!([issue(7, login, "deployed", json!(""))]));
        gh.on(
            "POST",
            "graphql",
            vec![ok(
                200,
                writers(login, "deployed", json!(""), &[], &[]),
                &[],
            )],
        );
        let mut calls = 0;
        let done = pass(
            &mut gh,
            &cfg,
            &mut |q| {
                assert_eq!(q, &Query::Deployed);
                calls += 1;
                Ok("configuration revision abc123".into())
            },
            "now",
        )
        .unwrap();
        assert_eq!(calls, usize::from(allowed));
        assert_eq!(done.answered == vec![7], allowed);
        assert_eq!(bodies(&gh)[0].contains("abc123"), allowed);
    }
}

#[test]
fn rate_limits_defer_at_every_door_stage() {
    for stage in [
        "list",
        "author",
        "comment",
        "close",
        "graphql-primary",
        "graphql-secondary",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wake = dir.path().join("wake.json");
        let cfg = config();
        let mut gh = github(
            true,
            json!([
                issue(1, "sam", "probe", json!("memory")),
                issue(2, "sam", "probe", json!("memory"))
            ]),
        );
        let now = burrow_github::Api::now(&gh);
        let reset = (now + 600).to_string();
        let (status, body) = match stage {
            "graphql-primary" => (
                200,
                json!({"errors":[{"type":"RATE_LIMITED","message":"budget exhausted"}]}),
            ),
            "graphql-secondary" => (
                200,
                json!({"errors":[{"message":"You have exceeded a secondary rate limit"}]}),
            ),
            _ => (403, json!({"message":"API rate limit exceeded"})),
        };
        for (method, path, replies) in &mut gh.answers {
            let matches = match stage {
                "list" => method == "GET" && path.ends_with("/issues"),
                "author" | "graphql-primary" | "graphql-secondary" => path == "graphql",
                "comment" => method == "POST" && path.contains("/issues/"),
                "close" => method == "PATCH",
                _ => false,
            };
            if matches {
                *replies = vec![ok(
                    status,
                    body.clone(),
                    &[
                        ("x-ratelimit-remaining", "0"),
                        ("x-ratelimit-reset", &reset),
                    ],
                )]
                .into();
            }
        }
        let result = burrow_github::deferred::run(Some(&wake), &mut gh, now, |api| {
            pass(api, &cfg, &mut answer, "now")
        });
        assert!(matches!(result, Ok(None)), "{stage}: {result:?}");
        let booked: Value = serde_json::from_slice(&std::fs::read(&wake).unwrap()).unwrap();
        assert_eq!(booked[""], now + 600, "{stage}");
        if stage != "close" {
            assert!(gh.asked("PATCH").is_empty(), "{stage}: request closed");
        }
    }
}

#[test]
fn a_permission_failure_mixed_with_a_rate_limit_remains_a_failure() {
    let cfg = config();
    let mut gh = github(
        true,
        json!([
            issue(1, "sam", "probe", json!("memory")),
            issue(2, "sam", "probe", json!("memory"))
        ]),
    );
    for (method, path, replies) in &mut gh.answers {
        if method == "POST" && path.contains("/issues/") {
            *replies = vec![
                ok(403, json!({"message":"rate limit exceeded"}), &[]),
                ok(403, json!({"message":"permission denied"}), &[]),
            ]
            .into();
        }
    }
    let api = &mut gh as &mut dyn burrow_github::Api;
    let error = pass(api, &cfg, &mut answer, "now").unwrap_err();
    assert!(error.retry_at.is_none(), "{error:?}");
    assert!(
        error.why.contains("#1") && error.why.contains("#2"),
        "{error}"
    );
}

/// A usage answer far past what a comment holds still posts every role's
/// total: the table leads, and only per-turn detail is cut, saying how much.
#[test]
fn a_usage_answer_too_big_for_a_comment_keeps_every_total() {
    usage_totals_survive(25, 4, false);
}

#[test]
fn usage_totals_survive_multiple_questions_and_oversized_tables() {
    usage_totals_survive(25, 4, true);
    usage_totals_survive(65, 8, true);
}

#[expect(clippy::too_many_lines, reason = "legacy test")]
fn usage_totals_survive(role_count: usize, project_count: usize, multiple: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let jobs = tmp.path().join("jobs");
    let roles: Vec<String> = (0..role_count)
        .map(|r| {
            if role_count > 25 {
                format!("role-{r:02}-{}", "long".repeat(20))
            } else {
                format!("role-{r:02}")
            }
        })
        .collect();
    let projects: Vec<String> = (0..project_count)
        .map(|j| {
            if role_count > 25 {
                format!("project-{j}-{}", "wide".repeat(20))
            } else {
                format!("project-{j}")
            }
        })
        .collect();
    // The large case grows the required table, not optional turn detail.
    let per_job = if role_count > 25 { 1 } else { 12 };
    let mut turns = 0;
    for (r, role) in roles.iter().enumerate() {
        for (j, project) in projects.iter().enumerate() {
            let job = jobs.join(format!("job-{r:02}-{j}"));
            fs::create_dir_all(&job).unwrap();
            fs::write(job.join("role"), role).unwrap();
            fs::write(job.join("project"), format!("/src/{project}")).unwrap();
            for n in 1..=per_job {
                let usage = json!({"type":"result","session_id":format!("s{r}-{j}"),
                    "usage":{"input_tokens":1,"output_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":4},
                    "total_cost_usd":n as f64 * 0.25});
                fs::write(job.join(format!("{n}.jsonl")), usage.to_string()).unwrap();
                fs::write(job.join(format!("{n}.started")), (100 + n).to_string()).unwrap();
                turns += 1;
            }
        }
    }
    let mut cfg = config();
    cfg.state_dir = tmp.path().join("state");
    cfg.jobs = Some(jobs);
    let m = crate::answer::Machine {
        cfg: &cfg,
        root: "/".into(),
        now: 1000,
        uid: 1,
        run: &crate::answer::Commands,
    };
    let whole = m.answer(&Query::parse("usage @0").unwrap()).unwrap();
    assert!(
        whole.len() > MAX_COMMENT,
        "{} bytes fit already",
        whole.len()
    );
    for totals in [false, true] {
        let query = if totals {
            "usage @0 --totals"
        } else {
            "usage @0"
        };
        let questions = if multiple {
            format!("memory\nunits\n{query}\nqueue\ndeployed")
        } else {
            query.into()
        };
        let mut gh = github(true, json!([issue(9, "sam", "x", json!(questions))]));
        pass(
            &mut gh,
            &cfg,
            &mut |q| {
                if matches!(q, Query::Usage { .. }) {
                    m.answer(q)
                } else {
                    Ok(format!("answer to {q}"))
                }
            },
            "now",
        )
        .unwrap();
        let pages = bodies(&gh);
        assert!(pages.iter().all(|p| p.len() <= MAX_COMMENT));
        if role_count > 25 {
            assert!(pages.len() > 1);
        }
        let body = pages.join("\n");
        // Every line of the required prefix appears verbatim, including the
        // summary's accounting qualifications and all four aggregation levels.
        let required = m
            .answer(&Query::parse("usage @0 --totals").unwrap())
            .unwrap();
        for line in required.lines() {
            assert!(body.lines().any(|l| l == line), "missing {line}");
        }
        if multiple {
            for q in ["memory", "units", "queue", "deployed"] {
                assert!(body.contains(&format!("answer to {q}")));
            }
        }
        let rows: Vec<String> = body
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let row = |r: &str| rows.iter().any(|l| l == r);
        assert!(
            row(&format!(
                "claude all all {turns} {turns} {} {} {} ${:.2} 0 0 0 0 0",
                2 * turns,
                3 * turns,
                4 * turns,
                turns as f64 * 0.25
            )),
            "{body}"
        );
        for role in &roles {
            assert!(
                row(&format!(
                    "claude {role} all {} {} {} {} {} ${:.2} 0 0 0 0 0",
                    per_job * project_count,
                    per_job * project_count,
                    2 * per_job * project_count,
                    3 * per_job * project_count,
                    4 * per_job * project_count,
                    0.25 * (per_job * project_count) as f64
                )),
                "{role}: {body}"
            );
            for project in &projects {
                assert!(
                    row(&format!(
                        "claude {role} {project} {per_job} {per_job} {} {} {} ${:.2} 0 0 0 0 0",
                        2 * per_job,
                        3 * per_job,
                        4 * per_job,
                        0.25 * per_job as f64
                    )),
                    "{role}: {body}"
                );
            }
        }
        assert!(body.contains("Cost:"));
        if !totals {
            assert!(body.contains("more lines cut, past what a comment holds)"));
        }
    }
}

#[test]
fn a_failed_usage_continuation_does_not_close_the_issue() {
    let mut gh = github(
        true,
        json!([issue(9, "sam", "x", json!("usage @0 --totals"))]),
    );
    for (method, path, replies) in &mut gh.answers {
        if method == "POST" && path.contains("/issues/") {
            *replies = vec![
                ok(201, json!({}), &[]),
                ok(500, json!({"message":"unavailable"}), &[]),
            ]
            .into();
        }
    }
    let result = pass(
        &mut gh,
        &config(),
        &mut |_| Ok("required row\n".repeat(20_000)),
        "now",
    );
    assert!(result.is_err());
    assert!(comments(&gh).len() >= 2);
    assert!(gh.asked("PATCH").is_empty());
}

#[test]
fn paginated_required_usage_is_scrubbed_before_splitting_and_fenced_safely() {
    let mut gh = github(true, json!([issue(9, "sam", "x", json!("usage --totals"))]));
    let secret = format!("gh{}_{}", "p", "Zz9".repeat(12));
    let line = format!("é{} {secret}\n", "`".repeat(65_000));
    pass(&mut gh, &config(), &mut |_| Ok(line.clone()), "now").unwrap();
    let pages = bodies(&gh);
    assert!(pages.len() > 1);
    assert!(
        pages
            .iter()
            .all(|p| p.len() <= MAX_COMMENT && !p.contains(&secret))
    );
    assert!(pages.join("\n").contains("[redacted]"));
    assert!(pages.join("\n").contains('é'));
    assert_eq!(gh.asked("PATCH").len(), 1);
}

#[path = "pass_secret_tests.rs"]
mod secret_tests;

/// `settings show` as a test has it say: what the machine runs for
/// `settings`, and the arguments it was given.
struct Show {
    code: i32,
    stdout: String,
    stderr: String,
    asked: std::cell::RefCell<Vec<(String, Vec<String>, bool)>>,
}

impl crate::answer::Run for Show {
    fn run(
        &self,
        program: &std::path::Path,
        args: &[&str],
        user: bool,
        _uid: u32,
    ) -> Result<crate::answer::Ran, String> {
        self.asked.borrow_mut().push((
            program.display().to_string(),
            args.iter().map(|a| a.to_string()).collect(),
            user,
        ));
        Ok(crate::answer::Ran {
            code: Some(self.code),
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
        })
    }
}

/// An author's issue asking `settings`, answered by the machine as it
/// answers it, with `show` standing in for burrow-settings: the comment
/// posted.
fn settings_comment(show: &Show) -> String {
    let mut gh = github(true, json!([issue(9, "sam", "probe", json!("settings\n"))]));
    let mut cfg = config();
    cfg.settings = Some(crate::SettingsTool {
        command: "/run/current-system/sw/bin/burrow-settings".into(),
        config: "/etc/burrow/settings.json".into(),
    });
    let root = tempfile::tempdir().unwrap();
    let machine = crate::answer::Machine {
        cfg: &cfg,
        root: root.path().to_path_buf(),
        now: 1_793_500_000,
        uid: 1001,
        run: show,
    };
    let done = pass(
        &mut gh,
        &cfg,
        &mut |q| machine.answer(q),
        "2026-11-01 14:00:00Z",
    )
    .unwrap();
    assert_eq!(done.answered, [9]);
    let asked = show.asked.borrow();
    assert_eq!(
        *asked,
        [(
            "/run/current-system/sw/bin/burrow-settings".to_string(),
            vec!["/etc/burrow/settings.json".to_string(), "show".to_string()],
            false
        )],
        "settings runs `show` alone, outside the user manager"
    );
    let posted = bodies(&gh);
    assert_eq!(posted.len(), 1);
    posted[0].clone()
}

#[test]
fn settings_is_answered_with_settings_show_scrubbed() {
    let secret = format!("gh{}_{}", "p", "Zz9".repeat(12));
    let show = Show {
        code: 0,
        stdout: format!(
            "Automated work: allow list\nallowed: o/a\npaused: o/r (left by {secret})\n"
        ),
        stderr: String::new(),
        asked: Default::default(),
    };
    let body = settings_comment(&show);
    assert!(
        body.contains("**`settings`**\n\n```text\nAutomated work: allow list\nallowed: o/a\npaused: o/r (left by [redacted])\n```"),
        "{body}"
    );
    assert!(!body.contains(&secret), "{body}");
}

#[test]
fn a_failed_settings_show_says_why_scrubbed() {
    let secret = format!("gh{}_{}", "p", "Zz9".repeat(12));
    let show = Show {
        code: 2,
        stdout: format!("half an answer with {secret}\n"),
        stderr: format!("can't read the overlay: token {secret} refused\n"),
        asked: Default::default(),
    };
    let body = settings_comment(&show);
    assert!(
        body.contains(
            "No answer: burrow-settings exited 2: can't read the overlay: token [redacted] refused"
        ),
        "{body}"
    );
    // What it printed before failing isn't an answer, and isn't posted.
    assert!(!body.contains("half an answer"), "{body}");
    assert!(!body.contains(&secret), "{body}");
}
