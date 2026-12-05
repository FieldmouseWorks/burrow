//! A GitHub on localhost holding one open PR and what was posted on it, as
//! `cn ingest` reads them, and the refs `cn` moves the ledger's anchor and
//! notes with. A request it doesn't know is refused and kept, so a `cn`
//! that reads something new fails the test rather than reading nothing.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

pub const REPO: &str = "sam/homelab";
pub const NUMBER: u64 = 5;
/// Where the PR's head branched off its base.
pub const BASE: &str = "fedcba9876543210fedcba9876543210fedcba98";

/// The PR and its posts.
pub struct Pr {
    pub head: String,
    /// Reviews, as GitHub lists them.
    pub reviews: Vec<Value>,
    /// Issue comments, as GitHub lists them.
    pub comments: Vec<Value>,
}

#[derive(Default)]
struct State {
    refs: HashMap<String, String>,
    commits: HashMap<String, Value>,
    made: u64,
    unknown: Vec<String>,
}

pub struct Github {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Github {
    /// Serves `pr` until the test ends.
    pub fn serve(pr: Pr) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let pr = Arc::new(pr);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let held = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (state, pr) = (Arc::clone(&held), Arc::clone(&pr));
                std::thread::spawn(move || serve(stream.unwrap(), &state, &pr));
            }
        });
        Self { url, state }
    }

    /// The requests it refused, each as `METHOD PATH`.
    pub fn unknown(&self) -> Vec<String> {
        self.state.lock().unwrap().unknown.clone()
    }
}

fn serve(stream: TcpStream, state: &Mutex<State>, pr: &Pr) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut words = first.split_whitespace();
    let (method, path) = (words.next().unwrap(), words.next().unwrap());
    let (status, answer) = {
        let mut state = state.lock().unwrap();
        let got = answer(&mut state, pr, method, path, &body);
        if got.is_none() {
            state.unknown.push(format!("{method} {path}"));
        }
        got.unwrap_or((404, json!({"message": "Not Found"})))
    };
    let text = answer.to_string();
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    )
    .unwrap();
}

fn user(login: &str, kind: &str) -> Value {
    json!({"login": login, "id": 1, "type": kind})
}

fn pull(pr: &Pr) -> Value {
    let repo = json!({"full_name": REPO, "default_branch": "main"});
    json!({
        "number": NUMBER,
        "state": "open",
        "title": "Use eval",
        "body": "Adds a helper.",
        "user": user("sam", "User"),
        "merged": false,
        "created_at": "2026-11-28T09:00:00Z",
        "updated_at": "2026-11-28T10:00:01Z",
        "merged_at": null,
        "merge_commit_sha": null,
        "auto_merge": null,
        "base": {"sha": BASE, "ref": "main", "repo": repo},
        "head": {"sha": pr.head, "ref": "topic", "repo": repo},
        "labels": [],
    })
}

/// GitHub's answer, or `None` for a request it doesn't know.
fn answer(
    state: &mut State,
    pr: &Pr,
    method: &str,
    path: &str,
    body: &Value,
) -> Option<(u16, Value)> {
    let missing = (404, json!({"message": "Not Found"}));
    let (path, _) = path.split_once('?').unwrap_or((path, ""));
    let rest = path.strip_prefix("/repos/")?;
    let parts: Vec<&str> = rest.splitn(3, '/').collect();
    let (repo, rest) = (
        format!("{}/{}", parts.first()?, parts.get(1)?),
        *parts.get(2)?,
    );
    let ours = repo == REPO;
    let pulls = format!("pulls/{NUMBER}");
    let issue = format!("issues/{NUMBER}");
    let head = format!("commits/{}", pr.head);
    Some(match (method, rest) {
        ("GET", r) if ours && r == pulls => (200, pull(pr)),
        ("GET", r) if ours && r == format!("{pulls}/reviews") => (200, json!(pr.reviews)),
        ("GET", r) if ours && r == format!("{issue}/comments") => (200, json!(pr.comments)),
        ("GET", r) if ours && r == format!("{issue}/timeline") => (200, json!([])),
        ("GET", r) if ours && r == format!("{head}/check-runs") => {
            (200, json!({"total_count": 0, "check_runs": []}))
        }
        ("GET", r) if ours && r == format!("{head}/statuses") => (200, json!([])),
        ("GET", r) if ours && r.starts_with("compare/") => (
            200,
            json!({"merge_base_commit": {"sha": BASE}, "files": []}),
        ),
        // The ledger's anchor and the notes, as `cn` moves them.
        ("GET", r) if r.starts_with("git/ref/") => {
            let name = format!("refs/{}", &r["git/ref/".len()..]);
            match state.refs.get(&format!("{repo} {name}")) {
                Some(sha) => (200, json!({"ref": name, "object": {"sha": sha}})),
                None => missing,
            }
        }
        ("GET", r) if r.starts_with("git/commits/") => {
            match state.commits.get(&r["git/commits/".len()..]) {
                Some(c) => (200, c.clone()),
                None => missing,
            }
        }
        ("POST", "git/blobs") | ("POST", "git/trees") => {
            state.made += 1;
            (201, json!({"sha": format!("{:040x}", state.made)}))
        }
        ("POST", "git/commits") => {
            state.made += 1;
            let sha = format!("{:040x}", state.made);
            let parents: Vec<Value> = body["parents"]
                .as_array()?
                .iter()
                .map(|p| json!({"sha": p}))
                .collect();
            let c = json!({"sha": sha, "message": body["message"], "parents": parents, "tree": {"sha": body["tree"]}});
            state.commits.insert(sha.clone(), c);
            (201, json!({"sha": sha}))
        }
        ("POST", "git/refs") => {
            let (name, sha) = (body["ref"].as_str()?, body["sha"].as_str()?);
            state.refs.insert(format!("{repo} {name}"), sha.into());
            (201, json!({"ref": name, "object": {"sha": sha}}))
        }
        ("PATCH", r) if r.starts_with("git/refs/") => {
            let name = format!("refs/{}", &r["git/refs/".len()..]);
            let sha = body["sha"].as_str()?;
            state.refs.insert(format!("{repo} {name}"), sha.into());
            (200, json!({"ref": name, "object": {"sha": sha}}))
        }
        _ => return None,
    })
}
