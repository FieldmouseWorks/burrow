//! What a notice asks of GitHub: its open issues, and opening, commenting on
//! and closing one.

use burrow_github::{Api, Error, call, encode};
use serde_json::{Value, json};

/// The notice's open issues, newest first, read from the issues themselves
/// (the search index lags a new one): not PRs, titled with its key in
/// brackets, carrying its label or none at all. GitHub drops the labels of an
/// issue opened by a login without push access, so the label can't be all
/// that finds it: one that came out bare still has to be found, or it would
/// get a twin and never close. So the label's own issues are asked for
/// first, which GitHub filters (a page, where every open issue can be many),
/// and every open issue only when none of those is the notice. Fails when
/// GitHub can't be asked, so that's never taken for "no issue".
pub struct Notice {
    pub number: u64,
    pub title: String,
    pub body: String,
}

pub fn open_issues(
    api: &mut dyn Api,
    repo: &str,
    label: &str,
    key: &str,
) -> Result<Vec<Notice>, Error> {
    let labelled = listed(
        api,
        &format!(
            "repos/{repo}/issues?state=open&labels={}&per_page=100",
            encode(label)
        ),
        label,
        key,
    )?;
    if !labelled.is_empty() {
        return Ok(labelled);
    }
    listed(
        api,
        &format!("repos/{repo}/issues?state=open&per_page=100"),
        label,
        key,
    )
}

/// The notice's issues among those every page from `first` lists.
fn listed(api: &mut dyn Api, first: &str, label: &str, key: &str) -> Result<Vec<Notice>, Error> {
    let tag = format!("[{key}]");
    let mut found = Vec::new();
    let mut path = Some(first.to_owned());
    while let Some(p) = path {
        let r = call(api, "GET", &p, None, None)?;
        let page = r.json()?;
        let issues = page
            .as_array()
            .ok_or_else(|| Error::said(format!("GET {p}: GitHub's answer isn't a list")))?;
        for issue in issues {
            let ours = issue["pull_request"].is_null()
                && issue["title"].as_str().is_some_and(|t| t.starts_with(&tag))
                && labelled_or_bare(issue, label);
            if let (true, Some(n)) = (ours, issue["number"].as_u64()) {
                found.push(Notice {
                    number: n,
                    title: issue["title"].as_str().unwrap_or_default().to_owned(),
                    body: issue["body"].as_str().unwrap_or_default().to_owned(),
                });
            }
        }
        path = r.next(&p);
    }
    Ok(found)
}

fn labels(issue: &Value) -> impl Iterator<Item = &str> {
    issue["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str())
}

/// GitHub's label names ignore case.
fn carries(issue: &Value, label: &str) -> bool {
    labels(issue).any(|l| l.eq_ignore_ascii_case(label))
}

/// Whether the issue carries `label` or none at all, in one pass over its
/// labels.
fn labelled_or_bare(issue: &Value, label: &str) -> bool {
    let mut labels = labels(issue).peekable();
    labels.peek().is_none() || labels.any(|l| l.eq_ignore_ascii_case(label))
}

/// The label, made if the repo hasn't got it. It fails when the repo may not
/// have it, so no issue is opened without its label: GitHub drops a label it
/// doesn't know rather than fail. A make that fails can still mean it's there
/// (it already was, or GitHub made it and the answer was lost), so GitHub is
/// asked which.
pub fn label(api: &mut dyn Api, repo: &str, label: &str, name: &str) -> Result<(), Error> {
    let made = call(
        api,
        "POST",
        &format!("repos/{repo}/labels"),
        Some(
            &json!({"name": label, "color": "B60205", "description": format!("{name}'s notices")}),
        ),
        None,
    );
    let Err(why) = made else { return Ok(()) };
    call(
        api,
        "GET",
        &format!("repos/{repo}/labels/{}", encode(label)),
        None,
        None,
    )
    .map(drop)
    .map_err(|_| why)
}

/// Opens the issue. GitHub drops the labels of a login without push access
/// and still answers 201, so its answer is read: a label it dropped is asked
/// for again on its own, and if that fails too the issue stands, bare, which
/// `open_issues` still finds, and the failure is the caller's to report.
/// Its number, once GitHub has made it.
pub fn create(
    api: &mut dyn Api,
    repo: &str,
    title: &str,
    body: &str,
    label: &str,
    assignee: Option<&str>,
) -> Result<u64, Error> {
    let mut issue = json!({"title": title, "body": body, "labels": [label]});
    if let Some(who) = assignee {
        issue["assignees"] = json!([who]);
    }
    let made = call(
        api,
        "POST",
        &format!("repos/{repo}/issues"),
        Some(&issue),
        None,
    )?
    .json()?;
    let n = made["number"].as_u64().ok_or_else(|| {
        Error::said(format!(
            "POST repos/{repo}/issues: its answer has no number"
        ))
    })?;
    if carries(&made, label) {
        return Ok(n);
    }
    call(
        api,
        "POST",
        &format!("repos/{repo}/issues/{n}/labels"),
        Some(&json!({"labels": [label]})),
        None,
    )
    .map(|_| n)
}

pub fn comment(api: &mut dyn Api, repo: &str, n: u64, body: &str) -> Result<(), Error> {
    call(
        api,
        "POST",
        &format!("repos/{repo}/issues/{n}/comments"),
        Some(&json!({"body": body})),
        None,
    )
    .map(drop)
}

/// Says why, then closes it, as `gh issue close --comment` does.
pub fn close(api: &mut dyn Api, repo: &str, n: u64, why: &str) -> Result<(), Error> {
    comment(api, repo, n, why)?;
    call(
        api,
        "PATCH",
        &format!("repos/{repo}/issues/{n}"),
        Some(&json!({"state": "closed"})),
        None,
    )
    .map(drop)
}

/// Publish changed facts on the existing notice without creating another one.
pub fn update(api: &mut dyn Api, repo: &str, n: u64, title: &str, body: &str) -> Result<(), Error> {
    call(
        api,
        "PATCH",
        &format!("repos/{repo}/issues/{n}"),
        Some(&json!({"title": title, "body": body})),
        None,
    )
    .map(drop)
}
