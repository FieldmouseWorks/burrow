//! What a stuck-role job is shown of a PR's discussion: the review
//! findings and the answers to them, by the accounts the repo's flow reads
//! them from alone (its `review_authors` and `flow_authors`), read by the
//! broker before the job starts. Anyone else's comment, review or thread
//! is left out, and the job is told not to look for more: a job acts on
//! text from its configured authors alone. The PR's follow-up issue is held
//! to the same: the one the broker hands the job is by the account the
//! machine's jobs act as, or by the flow's own ([`Accounts::followup`]).
use burrow_github::{Api, pages};
use conary_github::account::Accounts as Ids;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

/// The accounts a stuck-role job in a repo takes text from, from the
/// repo's flow configuration, each matched by its numeric id alone.
#[derive(Debug, Clone, PartialEq)]
pub struct Accounts {
    /// Whose findings and answers it's shown: the flow's `review_authors`
    /// and `flow_authors`.
    pub discussion: Ids,
    /// Who may have opened the PR's follow-up issue: the account the
    /// machine's jobs act as on GitHub (the flow's `job_login`), which a
    /// stuck-role job opens it as, and the flow's own (`flow_authors`).
    pub followup: Ids,
}

impl Accounts {
    /// Whether the account REST gives as `user` (an issue's `user`) may
    /// have opened a PR's follow-up issue: by its id, whatever its login.
    pub fn opened(&self, user: &Value) -> bool {
        by(&self.followup, user)
    }

    /// The follow-up openers' logins, for people to read.
    pub fn openers(&self) -> String {
        logins(&self.followup)
    }
}

/// Whether `user`, an account as REST gives it, is one of `accounts`, by
/// its numeric id: a login is a label anyone may take once it's free.
fn by(accounts: &Ids, user: &Value) -> bool {
    serde_json::from_value::<conary_github::api::User>(user.clone())
        .is_ok_and(|u| accounts.holds(&u))
}

/// `accounts`' logins, comma-separated.
fn logins(accounts: &Ids) -> String {
    accounts
        .iter()
        .map(|a| a.login.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The accounts of the flow in `repo`, from its configuration in `flow`
/// (`OWNER/NAME.json`, lowercased, as the machine renders them), or why a
/// stuck-role job there would have none to take text from.
pub fn accounts(flow: &Path, repo: &str) -> Result<Accounts, String> {
    let path = flow.join(format!("{}.json", repo.to_lowercase()));
    let text = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let cfg: conary_github::flow::Config =
        serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let settings = cfg.settings;
    let discussion: Ids = [&settings.review_authors, &settings.flow_authors]
        .into_iter()
        .collect();
    if discussion.is_empty() {
        return Err(format!(
            "the flow in {repo} reads findings from no account, so a stuck-role job would have none to read"
        ));
    }
    let job = settings.job_login.ok_or_else(|| {
        format!(
            "the flow in {repo} names no job_login, the account a stuck-role job opens the PR's follow-up issue as, \
             so the one it opened couldn't be told from anyone's"
        )
    })?;
    let mut followup = settings.flow_authors;
    followup.insert(job);
    Ok(Accounts {
        discussion,
        followup,
    })
}

/// PR `pr`'s review threads and review bodies by `authors`, each comment
/// quoted under who wrote it, and how many by anyone else were left out.
pub fn read(api: &mut dyn Api, repo: &str, pr: u64, authors: &Ids) -> Result<String, String> {
    let mut all = |path: String| -> Result<Vec<Value>, String> {
        Ok(pages(&mut *api, &path)
            .map_err(|e| format!("{repo}#{pr}'s discussion can't be read: {e}"))?
            .into_iter()
            .flat_map(|page| page.as_array().cloned().unwrap_or_default())
            .collect())
    };
    let comments = all(format!("repos/{repo}/pulls/{pr}/comments?per_page=100"))?;
    let reviews = all(format!("repos/{repo}/pulls/{pr}/reviews?per_page=100"))?;
    Ok(shown(&comments, &reviews, authors))
}

fn login(v: &Value) -> Option<&str> {
    v["user"]["login"].as_str()
}

/// What [`read`] shows of `comments` (review comments, REST's) and
/// `reviews`.
pub fn shown(comments: &[Value], reviews: &[Value], authors: &Ids) -> String {
    let theirs = |v: &Value| by(authors, &v["user"]);
    let said = |v: &Value| {
        format!(
            "{} wrote:\n{}\n",
            login(v).unwrap_or("(someone deleted)"),
            burrow_producer::brief::quote(v["body"].as_str().unwrap_or(""))
        )
    };
    let mut left = 0;
    // Threads by their first comment's id, in order.
    let mut threads: BTreeMap<u64, Vec<&Value>> = BTreeMap::new();
    for c in comments {
        if !theirs(c) {
            left += 1;
            continue;
        }
        let id = c["in_reply_to_id"]
            .as_u64()
            .or_else(|| c["id"].as_u64())
            .unwrap_or(0);
        threads.entry(id).or_default().push(c);
    }
    let mut out = String::new();
    for thread in threads.values() {
        let first = thread[0];
        let line = first["line"]
            .as_u64()
            .or_else(|| first["original_line"].as_u64())
            .map_or(String::new(), |l| format!(":{l}"));
        let _ = writeln!(
            out,
            "Review thread on {}{line}:",
            first["path"].as_str().unwrap_or("?")
        );
        for c in thread {
            out.push_str(&said(c));
        }
        out.push('\n');
    }
    for r in reviews {
        if r["body"].as_str().is_none_or(|b| b.trim().is_empty()) {
            continue;
        }
        if !theirs(r) {
            left += 1;
            continue;
        }
        let _ = writeln!(out, "A review's body:");
        out.push_str(&said(r));
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("(none)\n");
    }
    if left > 0 {
        let _ = writeln!(
            out,
            "({left} comments by other accounts are left out: they're not yours to act on.)"
        );
    }
    out.trim_end().to_owned()
}
