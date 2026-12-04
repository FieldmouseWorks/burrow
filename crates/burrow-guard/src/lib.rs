//! Reversibility-classed `PreToolUse` guard for host agent sessions (Claude
//! Code and Antigravity):
//!
//! - R0, undoable in seconds: allowed, silently in Claude Code or with
//!   `{"decision":"allow"}` in Antigravity (the default).
//! - R1, undoable only with a primitive: the primitive first, then allowed.
//!   A command that deletes or rewrites files gets a ZFS snapshot of the
//!   undo datasets (undo.rs).
//! - R2, a one-way door: the owner is asked. The ones a pattern can name
//!   are configured per-engine in `modules/engines/anthropic/r2.nix`
//!   (`permissions.ask` in Claude Code, `permissions.deny` in headless
//!   Antigravity); this asks for the ones a pattern can't: a
//!   force-push or delete of a default branch (push.rs), and firmware and
//!   Hetzner Robot calls with no undo (doors.rs).
//!
//! And it refuses outright, with nobody asked, a
//! force-push of any branch with no lease on the head its pusher saw
//! (push/lease.rs): the leased spelling does the same work, and
//! keeps it from dropping what another job pushed since.
//!
//! The command is read as text, line by line, so one nested in quotes
//! (`ssh host '…'`, `sh -c "…"`) counts the same as one typed bare.
//!

mod ansi_c;
pub mod config;
mod doors;
mod place;
mod push;
mod shell;
mod undo;
mod walk;

use std::path::PathBuf;
use std::time::SystemTime;

use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::Config;

/// Wire format spoken by `burrow-guard` on stdin/stdout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HookFormat {
    #[default]
    Claude,
    Antigravity,
}

impl HookFormat {
    /// Parse a `--format` argument (`claude` or `antigravity`).
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "claude" => Ok(Self::Claude),
            "antigravity" => Ok(Self::Antigravity),
            other => Err(format!(
                "unknown hook format {other:?} (expected claude or antigravity)"
            )),
        }
    }

    /// Decode a `PreToolUse` stdin payload for this harness into a canonical
    /// [`Hook`]. Fails closed on malformed payloads or missing shell command
    /// fields so schema drift never bypasses the guard.
    pub fn parse_hook(self, input: &[u8]) -> Result<Hook, String> {
        match self {
            Self::Claude => {
                serde_json::from_slice(input).map_err(|e| format!("the hook's input: {e}"))
            }
            Self::Antigravity => serde_json::from_slice::<AntigravityHook>(input)
                .map_err(|e| format!("the hook's input: {e}"))?
                .into_hook(),
        }
    }

    /// Output emitted when the guard permits a command without asking (`None`
    /// for silent allow in Claude Code).
    #[must_use]
    pub fn allow(self) -> Option<Value> {
        match self {
            Self::Claude => None,
            Self::Antigravity => Some(antigravity_allow()),
        }
    }

    /// Output emitted when the guard requires owner confirmation.
    #[must_use]
    pub fn ask(self, question: &str) -> Value {
        match self {
            Self::Claude => ask(question),
            Self::Antigravity => antigravity_ask(question),
        }
    }

    /// Output emitted when the guard refuses a command outright.
    #[must_use]
    pub fn deny(self, reason: &str) -> Value {
        match self {
            Self::Claude => deny(reason),
            Self::Antigravity => antigravity_deny(reason),
        }
    }
}

/// The hook's input, as Antigravity sends it on stdin (`hooks.md`, camelCase
/// protojson encoding).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityHook {
    pub tool_call: Option<AntigravityToolCall>,
    pub cwd: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityToolCall {
    pub name: Option<String>,
    pub args: Option<AntigravityToolArgs>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityToolArgs {
    #[serde(rename = "CommandLine")]
    pub command_line: Option<String>,
    #[serde(rename = "Cwd")]
    pub cwd: Option<String>,
}

impl AntigravityHook {
    /// Normalize an Antigravity `PreToolUse` payload into the canonical guard
    /// [`Hook`].
    pub fn into_hook(self) -> Result<Hook, String> {
        let tool_call = self
            .tool_call
            .ok_or_else(|| "the hook's input: missing toolCall".to_owned())?;
        let name = tool_call
            .name
            .filter(|n| !n.trim().is_empty())
            .ok_or_else(|| "the hook's input: missing toolCall.name".to_owned())?;
        if name == "run_command" {
            let args = tool_call
                .args
                .ok_or_else(|| "run_command missing CommandLine".to_owned())?;
            let command = args
                .command_line
                .ok_or_else(|| "run_command missing CommandLine".to_owned())?;
            let cwd = args.cwd.filter(|c| !c.is_empty()).or(self.cwd);
            Ok(Hook {
                tool_name: Some("Bash".to_owned()),
                tool_input: Some(Input {
                    command: Some(command),
                }),
                cwd,
            })
        } else {
            Ok(Hook {
                tool_name: Some(name),
                tool_input: None,
                cwd: self.cwd,
            })
        }
    }
}

/// The hook's input, as Claude Code sends it on stdin: a Bash command. The
/// rest of its fields are no business of the guard's.
#[derive(Debug, Default, Deserialize)]
pub struct Hook {
    pub tool_name: Option<String>,
    pub tool_input: Option<Input>,
    /// Where the command runs.
    pub cwd: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Input {
    pub command: Option<String>,
}

pub struct Guard<'a> {
    pub config: &'a Config,
    /// When the last undo snapshot was taken, as its mtime: one round per
    /// five seconds is plenty for a burst of commands.
    pub mark: PathBuf,
}

impl Guard<'_> {
    /// Why `hook`'s command is refused outright: there's a safe way to do the same, so there's nothing to ask.
    #[must_use]
    pub fn refusal(&self, hook: &Hook) -> Option<String> {
        if hook.tool_name.as_deref() != Some("Bash") {
            return None;
        }
        let cmd = hook
            .tool_input
            .as_ref()
            .and_then(|i| i.command.as_deref())
            .unwrap_or_default();
        push::unleased(cmd, &cwd(hook), &self.config.git)
    }

    /// What the hook says about `hook`'s command: `None` lets it run, a
    /// question asks the owner first.
    #[must_use]
    pub fn check(&self, hook: &Hook, now: SystemTime) -> Option<String> {
        if hook.tool_name.as_deref() != Some("Bash") {
            return None;
        }
        let cmd = hook
            .tool_input
            .as_ref()
            .and_then(|i| i.command.as_deref())
            .unwrap_or_default();
        let cwd = &cwd(hook);
        let mut asks = Vec::new();
        // The undo first, so a command the owner lets through at a question
        // has its snapshot too.
        if !self.config.snapshot_datasets.is_empty() && undo::destroys(cmd) {
            asks.extend(undo::snapshot(self.config, &self.mark, now));
        }
        asks.extend(push::asks(cmd, cwd, &self.config.git));
        asks.extend(doors::asks(cmd));
        asks.dedup();
        (!asks.is_empty()).then(|| asks.join(" "))
    }
}

/// Where `hook`'s command runs.
fn cwd(hook: &Hook) -> PathBuf {
    PathBuf::from(hook.cwd.as_deref().filter(|c| !c.is_empty()).unwrap_or("."))
}

/// The hook's answer that asks the owner `question`.
#[must_use]
pub fn ask(question: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "ask",
            "permissionDecisionReason": question,
        }
    })
}

/// The hook's answer that refuses the command for `reason`, asking no one:
/// for a command with a safe spelling of its own ([`Guard::refusal`]).
#[must_use]
pub fn deny(reason: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    })
}

/// Antigravity's answer allowing a tool call to proceed through normal policy.
#[must_use]
pub fn antigravity_allow() -> Value {
    json!({ "decision": "allow" })
}

/// Antigravity's answer requiring owner confirmation (ignores cached
/// permissions and prompts interactively; soft-denies in headless runs).
#[must_use]
pub fn antigravity_ask(question: &str) -> Value {
    json!({
        "decision": "force_ask",
        "reason": question,
    })
}

/// Antigravity's answer refusing a command outright.
#[must_use]
pub fn antigravity_deny(reason: &str) -> Value {
    json!({
        "decision": "deny",
        "reason": reason,
    })
}

/// Whether any line of `cmd` matches `re`, as `grep -E` reads it.
fn any_line(re: &Regex, cmd: &str) -> bool {
    cmd.split('\n').any(|line| re.is_match(line))
}

/// One of the guard's own patterns, which are fixed: a bad one is a bug the
/// tests catch.
fn pattern(re: &str) -> Regex {
    Regex::new(re).expect("the guard's patterns are valid")
}
