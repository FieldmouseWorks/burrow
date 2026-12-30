use super::{Api, Failed, MAX_RESPONSE_BYTES, Response};
use serde_json::Value;
use std::{
    ffi::OsString,
    thread,
    time::{Duration, Instant},
};

/// gh api, with -i so the status and headers come back too: as the login
/// it's run with, or with `token` when it's given one.
#[derive(Default)]
pub struct Gh {
    /// Executable to run; None uses gh from PATH.
    pub program: Option<OsString>,
    /// Authentication routing and the configured App environment.
    pub env: Vec<(OsString, OsString)>,
    /// Absolute deadline shared across requests and retry waits.
    pub until: Option<std::time::Instant>,
    /// What every call goes with (GH_TOKEN) in place of that login: an
    /// App's installation token a program minted itself.
    pub token: Option<String>,
    /// The command gh is run under, when it's to run as another user than
    /// this program (`runuser -u USER --`, for one root runs that acts as
    /// the machine's user): it runs `gh ...` itself, in this program's
    /// environment. Empty, gh is run as this program runs.
    pub via: Vec<OsString>,
    /// The account every call is about, when they name none (`rate_limit`):
    /// an App's gh takes its installation's token, as a GraphQL call's
    /// account, whatever repo or checkout is around.
    pub owner: Option<String>,
}

impl Api for Gh {
    fn request(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<Response, Failed> {
        gh_api(self, method, path, body, etag, self.owner.as_deref())
    }

    fn pause(&mut self, secs: u64) {
        let wait = Duration::from_secs(secs);
        thread::sleep(self.until.map_or(wait, |u| {
            wait.min(u.saturating_duration_since(Instant::now()))
        }));
    }

    fn graphql(&mut self, owner: &str, body: &Value) -> Result<Response, Failed> {
        gh_api(self, "POST", "graphql", Some(body), None, Some(owner))
    }
}

impl Gh {
    /// Fetch only an Actions job log. Retry in the caller's backfill queue.
    /// Logs contain terminal escapes and private data. Never print the bytes
    /// or include the response or gh diagnostics in an error.
    pub fn job_log(&self, repo: &str, job: i64) -> Result<Vec<u8>, super::Error> {
        if !super::repo_name(repo) || job <= 0 {
            return Err("invalid job".into());
        }
        let mut cmd = command(self, repo.split_once('/').map(|(owner, _)| owner));
        cmd.args([
            "api",
            "--allow-escape-sequences",
            &format!("repos/{repo}/actions/jobs/{job}/logs"),
        ]);
        let end = Instant::now() + Duration::from_secs(15);
        burrow_process::output(
            &mut cmd,
            None,
            self.until.map_or(end, |until| end.min(until)),
            8 * 1024 * 1024,
        )
        .ok()
        .filter(|out| out.status.success())
        .map(|out| out.stdout)
        .ok_or_else(|| "job log unavailable".into())
    }
}

/// What bounds one gh call: how long it runs when its Gh has no deadline
/// of its own, and the most of each output it may write.
pub(crate) struct Bounds {
    pub timeout: Duration,
    pub max: usize,
}

/// Every call's: two minutes, and MAX_RESPONSE_BYTES.
pub(crate) const BOUNDS: Bounds = Bounds {
    timeout: Duration::from_secs(120),
    max: MAX_RESPONSE_BYTES,
};

/// `gh api -i` under gh's `via`, with its `token` when there is one, else
/// as `owner`'s account when the call names none. Always bounded: by the
/// Gh's deadline, else BOUNDS' timeout; each output capped at BOUNDS'
/// max; and its body fed while both outputs are drained, so
/// a gh that writes before it has read all of it can't deadlock the call
/// ([`burrow_process::output`]).
fn gh_api(
    gh: &Gh,
    method: &str,
    path: &str,
    body: Option<&Value>,
    etag: Option<&str>,
    owner: Option<&str>,
) -> Result<Response, Failed> {
    gh_api_within(gh, method, path, body, etag, owner, &BOUNDS)
}

fn command(gh: &Gh, owner: Option<&str>) -> std::process::Command {
    let program = gh.program.as_deref().unwrap_or(std::ffi::OsStr::new("gh"));
    let mut cmd = burrow_process::prefixed(&gh.via, program);
    cmd.envs(gh.env.iter().cloned());
    if let Some(t) = &gh.token {
        cmd.env("GH_TOKEN", t);
    } else if let Some(owner) = owner {
        // gh-token goes by GH_REPO and the checkout's remotes before this
        // (account.rs), and they're not what the call is about.
        cmd.env("GH_TOKEN_OWNER", owner)
            .env_remove("GH_REPO")
            .env_remove("GIT_DIR")
            .current_dir("/");
    }
    cmd
}

pub(crate) fn gh_api_within(
    gh: &Gh,
    method: &str,
    path: &str,
    body: Option<&Value>,
    etag: Option<&str>,
    owner: Option<&str>,
    bounds: &Bounds,
) -> Result<Response, Failed> {
    let mut cmd = command(gh, owner);
    cmd.args(["api", "-i", "-X", method, path]);
    if let Some(tag) = etag {
        cmd.args(["-H", &format!("If-None-Match: {tag}")]);
    }
    if body.is_some() {
        cmd.args(["--input", "-"]);
    }
    let input = body.map(Value::to_string);
    let out = burrow_process::output(
        &mut cmd,
        input.as_deref().map(str::as_bytes),
        gh.until.unwrap_or_else(|| Instant::now() + bounds.timeout),
        bounds.max,
    )
    .map_err(|why| Failed {
        // One call past its own time is worth asking again (`call`'s
        // retries); past the caller's deadline, nothing is.
        transient: gh.until.is_none() && why.contains("time limit"),
        why: format!("gh: {why}"),
    })?;
    match parse(&String::from_utf8_lossy(&out.stdout)) {
        Some(r) => Ok(r),
        None => Failed::from_gh(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
    }
}

impl Failed {
    pub(crate) fn from_gh(err: String) -> Result<Response, Failed> {
        // Less the URL gh quotes (`Get "https://...": dial tcp ...`), whose
        // path names whatever the call was about.
        let lower = unquoted(&err).to_lowercase();
        let transient = [
            "connect",
            "timeout",
            "timed out",
            "eof",
            "reset",
            "tls",
            "no such host",
            "unreachable",
            "temporary",
        ]
        .iter()
        .any(|w| lower.contains(w));
        Err(Failed {
            why: format!("gh: {err}"),
            transient,
        })
    }
}

/// `said`, less what's between double quotes.
fn unquoted(said: &str) -> String {
    said.split('"').step_by(2).collect::<Vec<_>>().join(" ")
}

/// gh api -i's output: the status line, headers, a blank line, the body.
/// None when it printed no response (it never got one).
pub fn parse(out: &str) -> Option<Response> {
    // gh ends the status line with \n and GitHub's headers with \r\n, so the
    // head ends at whichever blank line comes first.
    let end = [
        out.find("\r\n\r\n").map(|i| (i, 4)),
        out.find("\n\n").map(|i| (i, 2)),
    ]
    .into_iter()
    .flatten()
    .min();
    let (head, body) = end.map_or((out, ""), |(i, n)| (&out[..i], &out[i + n..]));
    let mut lines = head.lines().map(|l| l.trim_end_matches('\r'));
    let status_line = lines.next()?;
    if !status_line.starts_with("HTTP/") {
        return None;
    }
    let status = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Some(Response {
        status,
        headers,
        body: body.to_string(),
    })
}
