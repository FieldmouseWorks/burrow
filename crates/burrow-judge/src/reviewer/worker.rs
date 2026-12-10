//! `burrow-reviewer look CONFIG ID`, a look's worker: runs inside the
//! per-engine isolated `DynamicUser` + `PrivateNetwork` unit, sees only its
//! look folder (`spec.json`, read-only `tree/`, `gate.sock`, and pre-created
//! `answer.json`), and speaks `conary-plugin/v5` (`Task::Job`,
//! `Context::Fresh`) to the selected engine plugin.
//!
//! No provider-specific CLI flags or environment variables live here. The
//! worker enforces strict JSON schema output, verifies engine/session/fresh
//! context/model/effort provenance, refuses any answer that quotes the
//! login token, and writes `answer.json` in place without renaming inside a
//! parent directory owned by `autoland-reviewer`.

use crate::reviewer::answer::{self, Answer};
use crate::reviewer::config::EngineConfig;
use burrow_producer::egress;
use conary_core::plugin::{
    Answer as PluginAnswer, CONTRACT, Capabilities, Choice, Context, Execution, Identity, Model,
    Negotiated, Next, Offers, Request, Response, Sandbox, Task,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const SPEC: &str = "spec.json";
pub const TREE: &str = "tree";
pub const GATE: &str = "gate.sock";
pub const ANSWER: &str = "answer.json";

/// Exit code emitted by plugins and `burrow-reviewer look` when an engine
/// refuses a run due to exhausted usage or quota limits.
pub const EXIT_REFUSED_USAGE: u8 = 2;

/// Structured failure returned by [`Worker::look`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookError {
    UsageRefused(String),
    Failed(String),
}

impl std::fmt::Display for LookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UsageRefused(msg) | Self::Failed(msg) => f.write_str(msg),
        }
    }
}

/// Environment variable naming the look's working tree directory.
pub const JUDGE_DIR_ENV: &str = "BURROW_JUDGE_DIR";
/// Environment variable carrying the strict JSON schema for structured output.
pub const JUDGE_SCHEMA_ENV: &str = "BURROW_JUDGE_JSON_SCHEMA";
/// Explicit Antigravity schema environment variable carrying the same schema.
pub const ANTIGRAVITY_SCHEMA_ENV: &str = "BURROW_ANTIGRAVITY_JSON_SCHEMA";

const SHOWN: usize = 24;
const FRAGMENT: usize = 6;

/// Loads a named systemd credential (only the selected engine's login).
pub type CredentialReader = Box<dyn Fn(&str) -> Result<Vec<u8>, String>>;

/// Runtime dependencies for executing a single look unit.
pub struct Worker {
    pub engines: BTreeMap<String, EngineConfig>,
    pub dir: PathBuf,
    pub home: PathBuf,
    pub read_credential: CredentialReader,
}

/// Written by the reviewer service in `SPEC` for the isolated look worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub engine: String,
    pub repo: String,
    pub prompt: String,
    #[serde(default)]
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Verified look output written to `ANSWER` (`answer.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Looked {
    pub engine: String,
    pub answer: Answer,
    pub session: String,
    #[serde(default)]
    pub model: Option<String>,
}

impl Looked {
    /// Parse `ANSWER` bytes and re-validate every field of [`Answer`].
    pub fn read(bytes: &[u8]) -> Result<Self, String> {
        let looked: Self = serde_json::from_slice(bytes)
            .map_err(|e| format!("the reviewer's look left no answer that reads: {e}"))?;
        if looked.engine.trim().is_empty() {
            return Err("the reviewer's look names no engine".into());
        }
        if looked.session.trim().is_empty() {
            return Err("the reviewer's look names no session".into());
        }
        if let Some(m) = &looked.model
            && (m.trim().is_empty() || !burrow_settings::roles::plain(m))
        {
            return Err("the reviewer's look names an invalid model".into());
        }
        let encoded = serde_json::to_string(&looked.answer).map_err(|e| e.to_string())?;
        answer::read(&encoded).map_err(|e| e.to_string())?;
        Ok(looked)
    }
}

struct AnswerViews<'a> {
    fields: Vec<&'a str>,
    fields_compact: Vec<String>,
    combined: Vec<String>,
    combined_compact: Vec<String>,
}

impl<'a> AnswerViews<'a> {
    fn new(ans: &'a Answer) -> Self {
        let mut fields = Vec::with_capacity(1 + ans.findings.len() * 4);
        fields.push(ans.summary.as_str());
        for f in &ans.findings {
            fields.push(f.path.as_str());
            fields.push(f.title.as_str());
            fields.push(f.body.as_str());
            fields.push(f.covers.as_str());
        }

        let mut all = String::from(&ans.summary);
        for f in &ans.findings {
            all.push_str(&f.path);
            all.push_str(&f.title);
            all.push_str(&f.body);
            all.push_str(&f.covers);
        }
        let mut combined = vec![all];

        if !ans.findings.is_empty() {
            let mut prose = String::from(&ans.summary);
            let mut findings_first = String::new();
            let mut findings_prose_first = String::new();
            for f in &ans.findings {
                prose.push_str(&f.title);
                prose.push_str(&f.body);
                prose.push_str(&f.covers);

                findings_first.push_str(&f.path);
                findings_first.push_str(&f.title);
                findings_first.push_str(&f.body);
                findings_first.push_str(&f.covers);

                findings_prose_first.push_str(&f.title);
                findings_prose_first.push_str(&f.body);
                findings_prose_first.push_str(&f.covers);
            }
            findings_first.push_str(&ans.summary);
            findings_prose_first.push_str(&ans.summary);
            combined.push(prose);
            combined.push(findings_first);
            combined.push(findings_prose_first);
        }

        if ans.findings.len() > 1 {
            let mut paths = String::new();
            let mut titles = String::new();
            let mut bodies = String::new();
            let mut covers = String::new();
            for f in &ans.findings {
                paths.push_str(&f.path);
                titles.push_str(&f.title);
                bodies.push_str(&f.body);
                covers.push_str(&f.covers);
            }
            combined.push(paths);
            combined.push(titles);
            combined.push(bodies);
            combined.push(covers);
        }

        let fields_compact = fields.iter().map(|s| strip_whitespace(s)).collect();
        let combined_compact = combined.iter().map(|s| strip_whitespace(s)).collect();
        Self {
            fields,
            fields_compact,
            combined,
            combined_compact,
        }
    }
}

fn strip_whitespace(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn collect_secrets(token: &str) -> Vec<String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut secrets = vec![trimmed.to_owned()];
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        collect_json_secrets(&value, &mut secrets);
    }
    secrets
}

fn collect_json_secrets(value: &serde_json::Value, out: &mut Vec<String>) {
    const SECRET_KEYS: &[&str] = &[
        "access_token",
        "refresh_token",
        "id_token",
        "token",
        "api_key",
        "client_secret",
        "accessToken",
        "refreshToken",
        "idToken",
        "apiKey",
        "clientSecret",
    ];
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if SECRET_KEYS.contains(&k.as_str())
                    && let Some(s) = v.as_str()
                {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                        out.push(trimmed.to_owned());
                    }
                } else {
                    collect_json_secrets(v, out);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_secrets(item, out);
            }
        }
        _ => {}
    }
}

fn has_window(secret: &[char], run: usize, haystacks: &[String]) -> bool {
    if run == 0 || secret.len() < run {
        return false;
    }
    let mut window = String::new();
    secret.windows(run).any(|w| {
        window.clear();
        window.extend(w);
        haystacks.iter().any(|h| h.contains(&window))
    })
}

fn covered_by_fragments(secret: &[char], run: usize, min_frag: usize, fields: &[&str]) -> bool {
    if run < min_frag || secret.len() < run {
        return false;
    }
    let mut covered = vec![false; secret.len()];
    let mut frag = String::new();
    for (i, w) in secret.windows(min_frag).enumerate() {
        frag.clear();
        frag.extend(w);
        if fields.iter().any(|field| field.contains(&frag)) {
            covered[i..i + min_frag].fill(true);
        }
    }
    let mut streak = 0usize;
    for hit in covered {
        if hit {
            streak += 1;
            if streak >= run {
                return true;
            }
        } else {
            streak = 0;
        }
    }
    false
}

fn holds_secret(views: &AnswerViews<'_>, secret: &str) -> bool {
    let chars: Vec<char> = secret.trim().chars().collect();
    if chars.is_empty() {
        return false;
    }
    let run = SHOWN.min(chars.len());
    if has_window(&chars, run, &views.combined) {
        return true;
    }
    if run >= FRAGMENT * 2 && covered_by_fragments(&chars, run, FRAGMENT, &views.fields) {
        return true;
    }
    let compact: Vec<char> = chars.into_iter().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return false;
    }
    let compact_run = SHOWN.min(compact.len());
    if has_window(&compact, compact_run, &views.combined_compact) {
        return true;
    }
    let compact_refs: Vec<&str> = views.fields_compact.iter().map(String::as_str).collect();
    compact_run >= FRAGMENT * 2
        && covered_by_fragments(&compact, compact_run, FRAGMENT, &compact_refs)
}

/// Refuse to publish an answer if its individual or combined fields leak a
/// 24-char window (or whole shorter token) of the engine's isolated login
/// secret, including extracted JSON credential values or multi-field splits.
pub fn holds_login(ans: &Answer, token: &str) -> Option<String> {
    let secrets = collect_secrets(token);
    if secrets.is_empty() {
        return None;
    }
    let views = AnswerViews::new(ans);
    let leaked = secrets.iter().any(|s| holds_secret(&views, s));
    leaked.then(|| "the reviewer's look quoted its own login: it answers nothing".into())
}

/// Build the `conary-plugin/v5` fresh-session job request sent to the selected
/// engine plugin.
pub fn plugin_request(spec: &Spec, workdir: &Path) -> Request {
    Request {
        contract: CONTRACT.into(),
        task: Task::Job {
            repo: spec.repo.clone(),
            workdir: workdir.to_string_lossy().into_owned(),
            prompt: spec.prompt.clone(),
            model: spec.model.clone(),
            effort: spec.effort.clone(),
        },
        execution: Some(Execution {
            choice: Some(Choice {
                engine: spec.engine.clone(),
                model: spec.model.clone(),
                effort: spec.effort.clone(),
            }),
            context: Context::Fresh,
        }),
        negotiated: Some(Negotiated {
            by: Identity {
                engine: spec.engine.clone(),
                session: None,
            },
            offers: Offers {
                models: spec
                    .model
                    .iter()
                    .map(|id| Model {
                        id: id.clone(),
                        efforts: spec.effort.iter().cloned().collect(),
                        context_tokens: None,
                        max_output_tokens: None,
                    })
                    .collect(),
                capabilities: Capabilities {
                    sandbox: Sandbox::Brings,
                    network: true,
                    devices: vec![],
                    mcp: false,
                },
                meters: vec![],
            },
        }),
    }
}

/// Validate one `conary-plugin/v5` plugin stdout response against `spec` and
/// parse its summary whole via [`answer::read`].
pub fn looked(printed: &[u8], spec: &Spec) -> Result<Looked, String> {
    let response: Response = serde_json::from_slice(printed)
        .map_err(|e| format!("{} plugin printed no response that reads: {e}", spec.engine))?;
    if response.contract != CONTRACT {
        return Err(format!(
            "{} plugin answered contract {:?}, not {CONTRACT:?}",
            spec.engine, response.contract
        ));
    }
    if response.by.engine != spec.engine {
        return Err(format!(
            "engine plugin answered as {:?}, not {:?}",
            response.by.engine, spec.engine
        ));
    }
    let session = response
        .by
        .session
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{} plugin run names no session", spec.engine))?;
    let executed = response
        .execution
        .ok_or_else(|| format!("{} plugin returned no execution provenance", spec.engine))?;
    if executed.context != Context::Fresh {
        return Err(format!(
            "{} plugin did not run a fresh session ({:?})",
            spec.engine, executed.context
        ));
    }
    let actual_model = match spec.model.as_deref() {
        Some(expected) => {
            if executed.model.as_deref() != Some(expected) {
                return Err(format!(
                    "{} plugin ran {:?}, not {expected}",
                    spec.engine, executed.model
                ));
            }
            Some(expected.to_owned())
        }
        None => match executed.model {
            None => None,
            Some(actual) => {
                if actual.trim().is_empty() || !burrow_settings::roles::plain(&actual) {
                    return Err(format!(
                        "{} plugin reported invalid model {actual:?}",
                        spec.engine
                    ));
                }
                Some(actual)
            }
        },
    };
    if spec.effort.is_some() && executed.effort != spec.effort {
        return Err(format!(
            "{} plugin ran effort {:?}, not {:?}",
            spec.engine, executed.effort, spec.effort
        ));
    }
    if executed.effort.is_some() && actual_model.is_none() {
        return Err(format!(
            "{} plugin reported effort {:?} without a model",
            spec.engine, executed.effort
        ));
    }
    let PluginAnswer::Job { summary, next } = response.answer else {
        return Err(format!("{} plugin returned a non-job answer", spec.engine));
    };
    if !matches!(next, Next::Done) {
        return Err(format!(
            "{} plugin did not finish its look ({next:?})",
            spec.engine
        ));
    }
    let parsed =
        answer::read(summary.trim()).map_err(|e| format!("{} plugin gave {e}", spec.engine))?;
    let out = Looked {
        engine: spec.engine.clone(),
        answer: parsed,
        session,
        model: actual_model,
    };
    Looked::read(&serde_json::to_vec(&out).map_err(|e| e.to_string())?)
}

impl Worker {
    /// Run the look once and write the validated answer into pre-created `ANSWER`.
    pub fn look(&self) -> Result<(), LookError> {
        let at = |e: std::io::Error, path: &Path| format!("{}: {e}", path.display());
        let spec_path = self.dir.join(SPEC);
        let spec: Spec = serde_json::from_slice(
            &fs::read(&spec_path).map_err(|e| LookError::Failed(at(e, &spec_path)))?,
        )
        .map_err(|e| LookError::Failed(format!("{}: {e}", spec_path.display())))?;
        let engine = self.engines.get(&spec.engine).ok_or_else(|| {
            LookError::Failed(format!(
                "no reviewer engine surface is configured for {}",
                spec.engine
            ))
        })?;
        let token_bytes = (self.read_credential)(&engine.credential).map_err(LookError::Failed)?;
        let token = String::from_utf8(token_bytes).map_err(|_| {
            LookError::Failed(format!("{} login credential isn't UTF-8 text", spec.engine))
        })?;
        let proxy = egress::bridge(&self.dir.join(GATE))
            .map_err(|e| LookError::Failed(format!("its bridge: {e}")))?;
        let tree = self.dir.join(TREE);
        if !tree.is_dir() {
            return Err(LookError::Failed(format!(
                "look tree {} does not exist",
                tree.display()
            )));
        }
        let schema_str = answer::schema().to_string();
        let request_bytes = serde_json::to_vec(&plugin_request(&spec, &tree))
            .map_err(|e| LookError::Failed(format!("encode plugin request: {e}")))?;

        let mut child = Command::new(&engine.plugin)
            .current_dir(&tree)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("TMPDIR", &self.home)
            .env("HTTPS_PROXY", &proxy)
            .env("https_proxy", &proxy)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env(JUDGE_DIR_ENV, &tree)
            .env(JUDGE_SCHEMA_ENV, &schema_str)
            .env(ANTIGRAVITY_SCHEMA_ENV, &schema_str)
            .env(&engine.credential_env, token.trim())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| LookError::Failed(format!("{}: {e}", engine.plugin.display())))?;

        let mut stdin = child.stdin.take().ok_or_else(|| {
            LookError::Failed(format!("{} plugin stdin unavailable", spec.engine))
        })?;
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&request_bytes);
            let _ = stdin.write_all(b"\n");
        });
        let out = child
            .wait_with_output()
            .map_err(|e| LookError::Failed(format!("{}: {e}", engine.plugin.display())))?;
        let _ = writer.join();
        if !out.status.success() {
            if out.status.code() == Some(i32::from(EXIT_REFUSED_USAGE)) {
                return Err(LookError::UsageRefused(format!(
                    "{} plugin refused for usage ({})",
                    spec.engine, out.status
                )));
            }
            return Err(LookError::Failed(format!(
                "{} plugin failed ({})",
                spec.engine, out.status
            )));
        }
        let res = looked(&out.stdout, &spec)
            .map_err(|why| LookError::Failed(format!("{why} (it exited {})", out.status)))?;
        if let Some(why) = holds_login(&res.answer, &token) {
            return Err(LookError::Failed(why));
        }
        let ans_path = self.dir.join(ANSWER);
        fs::write(
            &ans_path,
            serde_json::to_vec(&res).map_err(|e| LookError::Failed(e.to_string()))?,
        )
        .map_err(|e| LookError::Failed(at(e, &ans_path)))
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
