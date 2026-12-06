//! The keys the inbox's jobs are held under (`proj run --key KEY --join`):
//! each kind of job on an issue, and its whole start: what it's handed,
//! and how the issue's labels route and schedule it
//! ([`crate::cmd::New::fingerprint`]). A pass retried after an error past a
//! start (its record unwritten, say) joins the job it started, while it's
//! at work; an issue changed in its text or its labels is another key, and
//! the job started for it as it was is stopped ([`supersede`]), so neither
//! is a verdict on the issue as it was taken for one on it now, nor are
//! there two workers on it.
use super::enrollment::remember;
use crate::cmd::{New, halt, keys, let_go};
use crate::config::Config;
use crate::record::JobFile;
use crate::{Fail, io_fail};
use burrow_process::job_key::{digest, repo as named};

/// What a key is about: the `kind` of job (its worker, `issue`, or the
/// role that sorts or plans it) on `repo`'s issue `n`.
fn subject(kind: &str, repo: &str, n: &str) -> String {
    format!("inbox/{kind}/{}/{n}", named(repo))
}

/// The key the `kind` of job on `repo`'s issue `n` is held under, started
/// as `new` ([`New::fingerprint`]) in `project` with `task`. It's at most
/// 6 + 8 + 39 + 1 + 100 + 1 + 20 + 1 + 16 bytes (GitHub's longest owner and
/// name, u64's longest number), so always one proj takes.
pub(super) fn job_key(
    kind: &str,
    repo: &str,
    n: &str,
    new: &New,
    project: &str,
    task: &str,
) -> String {
    format!(
        "{}/{}",
        subject(kind, repo, n),
        digest([new.fingerprint(project, task)])
    )
}

/// A key [`job_key`] gives, as its subject and its parts: kind, owner,
/// name, number.
fn parse(key: &str) -> Option<(&str, [&str; 4])> {
    let (subject, digest) = key.rsplit_once('/')?;
    let parts: Vec<&str> = subject.strip_prefix("inbox/")?.split('/').collect();
    let [kind, owner, name, n] = parts[..] else {
        return None;
    };
    let hex = digest.len() == 16 && digest.bytes().all(|b| b.is_ascii_hexdigit());
    let number = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    (hex && number && [kind, owner, name].iter().all(|p| !p.is_empty()))
        .then_some((subject, [kind, owner, name, n]))
}

/// Whether `key` is one [`job_key`] gives for a job, of any kind, on one of
/// `repo`'s issues.
pub(super) fn of_repo(key: &str, repo: &str) -> bool {
    parse(key).is_some_and(|(_, [_, owner, name, _])| format!("{owner}/{name}") == named(repo))
}

/// Before the `kind` of job on `repo`'s issue `n` starts under `key`: a job
/// held under another of the issue's keys for that kind was started for the
/// issue as it was, and no record names it (its pass died first). It's
/// stopped if it's still at work, as the inbox stops a worker it retires
/// (kept terminal), and its key is let go. What can't be read or stopped
/// fails the start, for the next pass to try again.
pub(super) fn supersede(
    cfg: &Config,
    kind: &str,
    repo: &str,
    n: &str,
    key: &str,
) -> Result<(), Fail> {
    let subject = subject(kind, repo, n);
    for k in keys(cfg)? {
        if k == key || parse(&k).is_none_or(|(s, _)| s != subject) {
            continue;
        }
        let_go(cfg, &k, |job| {
            let at_work = job.at_work().map_err(|e| {
                Fail::new(
                    1,
                    format!(
                        "proj-inbox: can't tell whether {}, handed {repo}#{n} as it was, is still at work: {e}",
                        job.id
                    ),
                )
            })?;
            if !at_work {
                return Ok(());
            }
            let _held = job
                .lock()
                .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
            if kind == "issue" {
                remember(job, repo, n).map_err(|e| Fail::new(1, e))?;
            }
            halt(cfg, job, false)
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{New, job_key, of_repo, parse};

    /// [`job_key`], started with no setting in project `p`.
    fn key(kind: &str, repo: &str, n: &str, task: &str) -> String {
        job_key(kind, repo, n, &New::default(), "p", task)
    }

    #[test]
    fn a_key_is_its_subject_and_what_it_was_handed() {
        let k = key("issue", "Sam/Box", "9", "the issue");
        assert!(k.starts_with("inbox/issue/sam/box/9/"), "{k}");
        assert_eq!(k, key("issue", "sam/box", "9", "the issue"));
        assert_ne!(k, key("issue", "sam/box", "9", "the issue, edited"));
        assert_ne!(k, key("triage", "sam/box", "9", "the issue"));
        // Started otherwise: routed elsewhere, or in another project.
        let routed = New {
            role: Some("stuck".into()),
            ..New::default()
        };
        assert_ne!(
            k,
            job_key("issue", "sam/box", "9", &routed, "p", "the issue")
        );
        let elsewhere = New::default();
        assert_ne!(
            k,
            job_key("issue", "sam/box", "9", &elsewhere, "q", "the issue")
        );
        assert_eq!(parse(&k).map(|(s, _)| s), Some("inbox/issue/sam/box/9"));
        // GitHub's longest owner and name, and the longest number.
        let (owner, name) = ("o".repeat(39), "n".repeat(100));
        let long = key(
            "planner",
            &format!("{owner}/{name}"),
            &u64::MAX.to_string(),
            "x",
        );
        assert!(
            burrow_process::job_key::valid(&long),
            "{} bytes",
            long.len()
        );
    }

    #[test]
    fn a_repos_keys_are_its_own_and_only_those_job_key_gives() {
        let k = key("triage", "sam/box", "3", "x");
        assert!(of_repo(&k, "SAM/Box"));
        assert!(!of_repo(&k, "sam/boxer"));
        assert!(!of_repo(&key("issue", "sam/boxer", "3", "x"), "sam/box"));
        for other in [
            "inbox/issue/sam/box/9",
            "inbox/issue/sam/box/9/zz",
            "inbox/issue/sam/box/x/0123456789abcdef",
            "inbox/issue/sam/box/extra/9/0123456789abcdef",
            "fix/sam/box/9/0123456789abcdef",
        ] {
            assert!(!of_repo(other, "sam/box"), "{other}");
        }
    }
}
