//! One run of the check: judge the PR its event names, post each rule's
//! verdict on the event's head, and read the PR again.

use std::io::Write;

use serde_json::Value;

use crate::diff::{self, Diff};
use crate::github::{GitHub, Status};
use crate::rules::{self, AllowList, Rule};

/// What the run is for, from the event that started it.
#[derive(Clone, Debug)]
pub struct Event {
    /// OWNER/REPO.
    pub repo: String,
    /// The PR's number.
    pub number: u64,
    /// The head the event names, which this run's own check is on and its
    /// statuses go on: a re-run keeps it.
    pub head: String,
    /// How long a non-test code file may grow before it's split.
    pub lines: usize,
    /// Standing per-path waivers for `Rule::FileSize`.
    pub file_size_allow: AllowList,
    /// The run's page, which each status links.
    pub run_url: String,
}

/// How many times a run looks at a PR that keeps changing before it fails.
pub const LOOKS: usize = 10;

/// One rule's verdict on the PR as read.
struct Verdict {
    rule: Rule,
    passed: bool,
    /// The status's description: never the author's text.
    why: String,
    /// What the log says when it fails, for GitHub to show on the PR.
    error: Option<String>,
}

fn pass(rule: Rule, why: &str) -> Verdict {
    Verdict {
        rule,
        passed: true,
        why: why.to_owned(),
        error: None,
    }
}

/// What a run judges of the PR itself, read again after each post.
#[derive(Clone, PartialEq, Eq)]
struct Seen {
    base: String,
    title: String,
    body: String,
    /// The head's branch, and whether it's in the PR's own repo rather
    /// than a fork's.
    head: String,
    own: bool,
}

fn judge_file_size(diff: &Diff, lines: usize) -> Verdict {
    let over = diff.already_over.len();
    let crossed = diff.crossed.len();
    if over == 0 && crossed == 0 {
        return pass(
            Rule::FileSize,
            "all modified code files are within the size limit",
        );
    }
    let why = match (over, crossed) {
        (o, 0) => {
            format!("grows {o} code file(s) already past {lines} lines without a standing waiver")
        }
        (0, c) => format!("pushes {c} code file(s) past {lines} lines"),
        (o, c) => format!("grows {o} file(s) already past {lines} lines and pushes {c} past it"),
    };
    Verdict {
        rule: Rule::FileSize,
        passed: false,
        why: why.clone(),
        error: Some(format!(
            "::error title=File size::This PR {why} (test files and inline #[cfg(test)] blocks don't count). Split into modular files or add a standing waiver in .github/workflows/house.yml (file-size-allow)."
        )),
    }
}

/// A rule's verdict on the PR, and its diff.
fn judge(rule: Rule, pr: &Seen, diff: &Diff, event: &Event) -> Verdict {
    let Seen { title, body, .. } = pr;
    match rule {
        Rule::Title => match rules::title_style(title) {
            None => pass(rule, "the title is 'area: plain sentence'"),
            Some(what) => Verdict {
                rule,
                passed: false,
                why: format!("the title isn't 'area: plain sentence': {what}"),
                error: Some(format!(
                    "::error title=PR title::This PR's title isn't in the house style: {what}. The steward squash-merges, so the title is the subject main gets, and the house rules want it as 'area: plain sentence', the area being the module, directory or tool the change is about. Lowercase after the colon, no trailing period, no feat:/fix: types. Editing the title runs this again."
                )),
            },
        },
        Rule::FileSize => judge_file_size(diff, event.lines),
        Rule::Branch => {
            if !(pr.own && rules::renovate_claims(&pr.head, body)) {
                pass(rule, "the head isn't on a branch Renovate takes as its own")
            } else {
                Verdict {
                    rule,
                    passed: false,
                    why: format!(
                        "the head is under '{}' but Renovate didn't open this PR",
                        rules::RENOVATE_PREFIX
                    ),
                    error: Some(format!(
                        "::error title=Renovate's branch::This PR's head branch is under '{prefix}', Renovate's branch prefix, but Renovate didn't open it. Renovate takes every branch under '{prefix}' as its own: it renames the PR's title '... - abandoned', which the steward would squash onto main, and may rebase over the branch or close the PR. Push the work to a branch outside '{prefix}' (git push origin HEAD:refs/heads/AREA/TOPIC), open the PR from there and close this one.",
                        prefix = rules::RENOVATE_PREFIX
                    )),
                }
            }
        }
        Rule::Mention => {
            let wrote = match (rules::mentions(title), rules::mentions(body)) {
                (false, false) => {
                    return pass(
                        rule,
                        "the title and body don't write the connector's mention",
                    );
                }
                (true, false) => "title",
                (false, true) => "body",
                (true, true) => "title and body",
            };
            Verdict {
                rule,
                passed: false,
                why: format!("the {wrote} writes the review connector's mention"),
                error: Some(format!(
                    "::error title=The connector's mention::This PR's {wrote} writes '{mention}', the mention that calls Codex's GitHub connector, in backticks or not. Write 'the connector's bare review mention' (or 'the connector's mention') in its place. Editing the title or body runs this again.",
                    mention = rules::MENTION
                )),
            }
        }
    }
}

fn say(out: &mut dyn Write, line: &str) -> Result<(), String> {
    writeln!(out, "{line}").map_err(|e| format!("the log: {e}"))
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

/// What the run found in a diff, for the log. Paths are printed quoted, so
/// none can start a line the runner would read as a workflow command.
fn found(out: &mut dyn Write, diff: &Diff, event: &Event) -> Result<(), String> {
    for (file, length) in &diff.crossed {
        say(
            out,
            &format!(
                "pushed past {} lines: {file:?}, {length} lines",
                event.lines
            ),
        )?;
    }
    for (file, length) in &diff.already_over {
        say(
            out,
            &format!(
                "already past {} lines and grown (no standing waiver): {file:?}, {length} lines",
                event.lines
            ),
        )?;
    }
    Ok(())
}

/// Judge the PR as it is now, not as the event saw it, post the verdicts on
/// the event's head, then read the PR again.
pub fn run(event: &Event, gh: &dyn GitHub, out: &mut dyn Write) -> Result<bool, String> {
    let status = |rule: Rule, passed: bool, description: String| Status {
        context: rules::status_context(rule, event.number),
        state: if passed { "success" } else { "failure" },
        description,
        target_url: event.run_url.clone(),
    };
    let mut judged: Option<Seen> = None;
    let mut diff: Option<(String, Diff)> = None;
    let mut looks = 0;
    loop {
        let pr = gh.pull(event.number)?;
        if text(&pr["head"], "sha") != event.head {
            say(
                out,
                &format!(
                    "the PR's head is no longer {}: the run for its new one judges it",
                    event.head
                ),
            )?;
            return Ok(true);
        }
        let seen = Seen {
            base: text(&pr["base"], "ref").to_owned(),
            title: text(&pr, "title").to_owned(),
            body: text(&pr, "body").replace('\r', ""),
            head: text(&pr["head"], "ref").to_owned(),
            own: text(&pr["head"]["repo"], "full_name") == event.repo,
        };
        if judged.as_ref() == Some(&seen) {
            return Ok(true);
        }
        if looks == LOOKS {
            say(
                out,
                "::error title=Kept changing::This PR kept changing while the house check read it. Edit it to check it again.",
            )?;
            for rule in Rule::ALL {
                let why = "the PR kept changing while this ran: edit it to check again";
                gh.post(&event.head, &status(rule, false, why.to_owned()))?;
            }
            return Ok(true);
        }
        looks += 1;
        if judged.is_some() {
            say(out, "the PR changed while this ran: judging it again")?;
        }
        let base = text(&pr["base"], "sha");
        if diff.as_ref().is_none_or(|(at, _)| at != base) {
            let read = diff::read(gh, base, &event.head, event.lines, &event.file_size_allow)?;
            found(out, &read, event)?;
            diff = Some((base.to_owned(), read));
        }
        let (_, read) = diff.as_ref().expect("read above");
        let verdicts: Vec<Verdict> = Rule::ALL
            .iter()
            .map(|rule| judge(*rule, &seen, read, event))
            .collect();
        for v in &verdicts {
            if let Some(error) = &v.error {
                say(out, error)?;
            }
            say(out, &format!("{}: {}", v.rule.name(), v.why))?;
        }
        if !seen.own {
            return Ok(verdicts.iter().all(|v| v.passed));
        }
        for v in verdicts {
            gh.post(&event.head, &status(v.rule, v.passed, v.why))?;
        }
        judged = Some(seen);
    }
}
