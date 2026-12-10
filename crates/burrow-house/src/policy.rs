//! Gate check rejecting role engine, model identifier, and effort policy
//! pinned outside the declared settings schema and its defaults.
//!
//! Policy is distinguished from engine protocol dispatch, supported-value
//! validation, test fixtures, historical pre-engine records, and issue
//! priority labels. Deliberate execution exceptions belong in settings with
//! stated reasons rather than broad lint exclusions.

use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::rules;

mod nix;
pub(crate) mod nix_eval;
pub(crate) mod nix_lex;
mod rust;
mod rust_expr;
mod rust_lex;
mod rust_pins;
mod rust_role;
mod rust_str;

/// The class of undeclared policy pin a finding reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// Code branches on a role to pin or override its engine, or Nix pins a
    /// role's engine directly outside settings.
    RoleEngineOverride,
    /// Role engine resolution falls back to a hardcoded engine literal
    /// outside the settings schema's declared defaults.
    FallbackEnginePin,
    /// Code branches on a role to pin, require, or restrict a model or effort.
    RoleModelOrEffortRule,
    /// A concrete model identifier appears in non-test source or tracked Nix.
    HardcodedModelId,
    /// A concrete effort level is pinned outside declared settings and
    /// supported-value validation.
    HardcodedEffortPin,
    /// A concrete model value is pinned outside declared settings and runtime
    /// passthrough.
    HardcodedModelPin,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::RoleEngineOverride => "role-engine-override",
            Kind::FallbackEnginePin => "fallback-engine-pin",
            Kind::RoleModelOrEffortRule => "role-model-or-effort-rule",
            Kind::HardcodedModelId => "hardcoded-model-id",
            Kind::HardcodedEffortPin => "hardcoded-effort-pin",
            Kind::HardcodedModelPin => "hardcoded-model-pin",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One policy violation found in a tracked Rust or Nix file.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub path: String,
    pub line: usize,
    pub kind: Kind,
    pub detail: String,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}: [{}] {}",
            self.path, self.line, self.kind, self.detail
        )
    }
}

/// Which paths under a repository root to scan and which prefixes hold test
/// fixtures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub paths: Vec<String>,
    pub test_paths: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            paths: vec!["crates".into(), "modules".into()],
            test_paths: vec!["tests".into()],
        }
    }
}

/// Summary of one tree scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub files_checked: usize,
    pub findings: Vec<Finding>,
}

/// Check a single Rust source file (relative path `path`). Test files and
/// inline `#[cfg(test)]` blocks are ignored as test fixtures.
pub fn check_rust(path: &str, content: &str) -> Vec<Finding> {
    let norm = normalize_rel(path);
    if rules::is_test(&norm) {
        return Vec::new();
    }
    let mut findings = rust::check_source(&norm, content);
    findings.sort();
    findings.dedup();
    findings
}

/// Check a single Nix source file (relative path `path`).
pub fn check_nix(path: &str, content: &str) -> Vec<Finding> {
    let norm = normalize_rel(path);
    let mut findings = nix::check_source(&norm, content);
    findings.sort();
    findings.dedup();
    findings
}

/// Scan `root` according to `options`, failing closed if a configured path is
/// missing or no Rust/Nix files are scanned.
pub fn check_tree(root: &Path, options: &Options) -> Result<Report, String> {
    if options.paths.is_empty() {
        return Err("role-policy: no paths to scan".into());
    }
    let mut files = Vec::new();
    let test_prefixes: Vec<String> = options
        .test_paths
        .iter()
        .map(|p| normalize_rel(p))
        .filter(|p| !p.is_empty())
        .collect();

    for rel in &options.paths {
        let clean = normalize_rel(rel);
        let target = if clean.is_empty() || clean == "." {
            root.to_path_buf()
        } else {
            root.join(&clean)
        };
        if !target.exists() {
            return Err(format!(
                "role-policy: scan path {:?} does not exist under {}",
                rel,
                root.display()
            ));
        }
        collect_files(root, &target, &test_prefixes, &mut files)?;
    }

    files.sort();
    files.dedup();
    if files.is_empty() {
        return Err(format!(
            "role-policy: no .rs or .nix files found under {}",
            root.display()
        ));
    }

    let mut findings = Vec::new();
    for rel in &files {
        let full = root.join(rel);
        let content = fs::read_to_string(&full)
            .map_err(|e| format!("role-policy: {}: {e}", full.display()))?;
        if rel.ends_with(".rs") {
            findings.extend(check_rust(rel, &content));
        } else if rel.ends_with(".nix") {
            findings.extend(check_nix(rel, &content));
        }
    }
    findings.sort();
    findings.dedup();
    Ok(Report {
        files_checked: files.len(),
        findings,
    })
}

fn collect_files(
    root: &Path,
    current: &Path,
    test_prefixes: &[String],
    out: &mut Vec<String>,
) -> Result<(), String> {
    if current == root {
        let meta = fs::metadata(current)
            .map_err(|e| format!("role-policy: {}: {e}", current.display()))?;
        if !meta.is_dir() {
            return Ok(());
        }
        return walk_dir(root, current, test_prefixes, out);
    }

    let name = current
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let rel = current
        .strip_prefix(root)
        .map_err(|e| format!("role-policy: {}: {e}", current.display()))?;
    let rel = normalize_rel(&rel.to_string_lossy());
    if is_excluded_test(&rel, test_prefixes) {
        return Ok(());
    }

    let meta = fs::symlink_metadata(current)
        .map_err(|e| format!("role-policy: {}: {e}", current.display()))?;
    if meta.file_type().is_symlink() {
        if current.parent() == Some(root) && (name == "result" || name.starts_with("result-")) {
            return Ok(());
        }
        let is_source_ext = rel.ends_with(".rs") || rel.ends_with(".nix");
        return match fs::metadata(current) {
            Ok(target) if target.is_dir() => Err(format!(
                "role-policy: symlinked directory {rel:?} is not allowed under scan root"
            )),
            Ok(_) if is_source_ext || target_has_source_ext(current) => Err(format!(
                "role-policy: symlinked source file {rel:?} is not allowed under scan root"
            )),
            Ok(_) => Ok(()),
            Err(e) => Err(format!(
                "role-policy: broken symlink {rel:?} under scan root: {e}"
            )),
        };
    }
    if meta.is_file() {
        if rel.ends_with(".rs") || rel.ends_with(".nix") {
            out.push(rel);
        }
        return Ok(());
    }
    if !meta.is_dir() {
        return Ok(());
    }
    if is_ignored_metadata_dir(name) {
        return Ok(());
    }
    walk_dir(root, current, test_prefixes, out)
}

fn is_ignored_metadata_dir(name: &str) -> bool {
    matches!(name, ".git" | ".direnv" | ".jj" | ".hg" | ".svn" | "target")
}

fn target_has_source_ext(path: &Path) -> bool {
    fs::canonicalize(path)
        .ok()
        .and_then(|p| p.extension().and_then(|e| e.to_str()).map(str::to_owned))
        .is_some_and(|ext| matches!(ext.as_str(), "rs" | "nix"))
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    test_prefixes: &[String],
    out: &mut Vec<String>,
) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("role-policy: {}: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("role-policy: {}: {e}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        collect_files(root, &entry.path(), test_prefixes, out)?;
    }
    Ok(())
}

fn is_excluded_test(rel: &str, test_prefixes: &[String]) -> bool {
    if rules::is_test(rel) {
        return true;
    }
    test_prefixes
        .iter()
        .any(|prefix| rel == prefix || rel.starts_with(&format!("{prefix}/")))
}

fn normalize_rel(path: &str) -> String {
    let stripped = path.replace('\\', "/");
    let stripped = stripped.trim_start_matches("./");
    stripped.trim_matches('/').to_owned()
}

/// Whether `path` is the single settings schema file that declares the
/// pipeline's default role route and supported effort catalog.
pub(crate) fn is_settings_schema(path: &str) -> bool {
    path == "crates/burrow-settings/src/schema.rs"
        || path.ends_with("/crates/burrow-settings/src/schema.rs")
}

/// Whether `text` names a concrete model identifier, ignoring dotfile path
/// permissions in systemd tmpfiles rules.
pub(crate) fn contains_model_id(text: &str) -> bool {
    if !rules::model(text) {
        return false;
    }
    static TMPFILES_DOTDIR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|[\s/])\.gemini\s+0[0-7]{3}\b").expect("dotdir pattern compiles")
    });
    let cleaned = TMPFILES_DOTDIR.replace_all(text, " ");
    rules::model(&cleaned)
}

/// Standard effort level words used only as a fallback hint in `match role`
/// expressions when the enclosing context does not otherwise name `effort`.
pub(crate) fn is_standard_effort_word(value: &str) -> bool {
    matches!(value, "low" | "medium" | "high" | "xhigh" | "max")
}

/// Whether `value` has valid engine-plugin name syntax (`^[a-z0-9][a-z0-9-]*$`,
/// matching `burrow_settings::roles::valid_engine_name`).
pub(crate) fn is_valid_engine_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `value` is accepted by `burrow_settings::roles::plain`
/// (`!s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:[]-".contains(&b))`).
pub(crate) fn is_plain_policy_label(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:[]-".contains(&b))
}

/// Whether a string is an empty/syntactic placeholder rather than an engine
/// plugin name. Never exempts any string accepted by `valid_engine_name` or
/// `burrow_settings::roles::plain`.
pub(crate) fn is_engine_placeholder(value: &str) -> bool {
    let trimmed = value.trim();
    if is_valid_engine_name(trimmed) || is_plain_policy_label(trimmed) {
        return false;
    }
    trimmed.is_empty()
        || trimmed.starts_with('$')
        || trimmed.starts_with('{')
        || trimmed.starts_with('<')
        || !trimmed.bytes().any(|b| b.is_ascii_alphanumeric())
        || trimmed
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || b"-_".contains(&b)))
}

/// Whether a string looks like an empty/syntactic placeholder or UI display
/// prose rather than a pinned model or effort value (e.g. `""`, `"<model>"`,
/// `"$effort"`, `"engine's own model"`). Never exempts any string accepted by
/// `burrow_settings::roles::plain` (including `"budget"`, `"BUDGET"`, `"FAST"`,
/// `"--budget"`, `"-"`, `"EFFORT"`, or `"MODEL"`).
pub(crate) fn is_value_placeholder(value: &str) -> bool {
    let trimmed = value.trim();
    if is_plain_policy_label(trimmed) {
        return false;
    }
    trimmed.is_empty()
        || trimmed.starts_with('$')
        || trimmed.starts_with('{')
        || trimmed.starts_with('<')
        || !trimmed.bytes().any(|b| b.is_ascii_alphanumeric())
        || trimmed
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || b"._:[]-@/".contains(&b)))
}

/// Exact usage-string metavariables allowed ONLY after space-separated flags in
/// explicit Rust usage/help text (e.g. `Usage: ... --effort EFFORT`).
pub(crate) fn is_cli_usage_metavar(value: &str) -> bool {
    matches!(value, "EFFORT" | "MODEL" | "LEVEL" | "VALUE")
}
