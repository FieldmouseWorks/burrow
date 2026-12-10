//! Gate check enforcing that authorized door authors are declared once
//! (`burrow.authors` in `modules/common.nix`) and every issue door reads from
//! `config.burrow.authors` rather than declaring or reading a per-door list.
//!
//! Distinct non-door options (PR-author allowlists in `autoland` and
//! `watchdog.degradations`, ledger reviewer accounts, and plugin-mutation
//! `settings.owners`) are exempted strictly at their exact file, option, and
//! binding paths.

use std::fmt;
use std::fs;
use std::path::Path;

mod nix;

pub(super) const CANONICAL_FILE: &str = "modules/common.nix";
pub(super) const CANONICAL_OPTION: &str = "burrow.authors";

/// The class of `authors-once` violation a finding reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// `modules/common.nix` did not declare `options.burrow.authors`.
    MissingCanonicalOption,
    /// A module declared a second door-authors option (or a second
    /// `burrow.authors` outside `modules/common.nix`).
    DuplicateOption,
    /// A module read or passed door `authors` from somewhere other than
    /// `config.burrow.authors`.
    NonCanonicalRead,
    /// A module wrote to a per-door `burrow.<other>.authors` option.
    DeletedOptionWrite,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::MissingCanonicalOption => "missing-canonical-option",
            Kind::DuplicateOption => "duplicate-option",
            Kind::NonCanonicalRead => "non-canonical-read",
            Kind::DeletedOptionWrite => "deleted-option-write",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One `authors-once` violation in a tracked Nix file.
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

/// Which paths under a repository root to scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub paths: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            paths: vec!["modules".into()],
        }
    }
}

/// Summary of one tree scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub files_checked: usize,
    pub findings: Vec<Finding>,
}

/// Check a single Nix module file (relative path `path`).
pub fn check_nix(path: &str, content: &str) -> Vec<Finding> {
    let norm = normalize_rel(path);
    let (mut findings, _) = nix::check_file(&norm, content);
    findings.sort();
    findings.dedup();
    findings
}

/// Scan `root` according to `options`, failing closed on missing scan paths,
/// symlinks, empty scans, or a missing `burrow.authors` declaration in
/// `modules/common.nix`.
pub fn check_tree(root: &Path, options: &Options) -> Result<Report, String> {
    if options.paths.is_empty() {
        return Err("authors-once: no paths to scan".into());
    }
    let mut files = Vec::new();
    for rel in &options.paths {
        let clean = normalize_rel(rel);
        let target = if clean.is_empty() || clean == "." {
            root.to_path_buf()
        } else {
            root.join(&clean)
        };
        if !target.exists() {
            return Err(format!(
                "authors-once: scan path {:?} does not exist under {}",
                rel,
                root.display()
            ));
        }
        collect_nix_files(root, &target, &mut files)?;
    }

    files.sort();
    files.dedup();
    if files.is_empty() {
        return Err(format!(
            "authors-once: no .nix files found under {}",
            root.display()
        ));
    }

    let mut findings = Vec::new();
    let mut canonical_count = 0usize;
    for rel in &files {
        let full = root.join(rel);
        let content = fs::read_to_string(&full)
            .map_err(|e| format!("authors-once: {}: {e}", full.display()))?;
        let (file_findings, declared_canonical) = nix::check_file(rel, &content);
        findings.extend(file_findings);
        canonical_count += declared_canonical;
    }

    if canonical_count == 0 {
        findings.push(Finding {
            path: CANONICAL_FILE.to_owned(),
            line: 1,
            kind: Kind::MissingCanonicalOption,
            detail: format!("{CANONICAL_FILE} must declare {CANONICAL_OPTION}"),
        });
    }

    findings.sort();
    findings.dedup();
    Ok(Report {
        files_checked: files.len(),
        findings,
    })
}

fn collect_nix_files(root: &Path, current: &Path, out: &mut Vec<String>) -> Result<(), String> {
    if current == root {
        let meta = fs::metadata(current)
            .map_err(|e| format!("authors-once: {}: {e}", current.display()))?;
        if !meta.is_dir() {
            return Ok(());
        }
        return walk_dir(root, current, out);
    }

    let name = current
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let rel = current
        .strip_prefix(root)
        .map_err(|e| format!("authors-once: {}: {e}", current.display()))?;
    let rel = normalize_rel(&rel.to_string_lossy());

    let meta = fs::symlink_metadata(current)
        .map_err(|e| format!("authors-once: {}: {e}", current.display()))?;
    if meta.file_type().is_symlink() {
        if current.parent() == Some(root) && (name == "result" || name.starts_with("result-")) {
            return Ok(());
        }
        return match fs::metadata(current) {
            Ok(target) if target.is_dir() => Err(format!(
                "authors-once: symlinked directory {rel:?} is not allowed under scan root"
            )),
            Ok(_) if rel.ends_with(".nix") || target_is_nix(current) => Err(format!(
                "authors-once: symlinked Nix file {rel:?} is not allowed under scan root"
            )),
            Ok(_) => Ok(()),
            Err(e) => Err(format!(
                "authors-once: broken symlink {rel:?} under scan root: {e}"
            )),
        };
    }
    if meta.is_file() {
        if rel.ends_with(".nix") {
            out.push(rel);
        }
        return Ok(());
    }
    if !meta.is_dir() || is_ignored_metadata_dir(name) {
        return Ok(());
    }
    walk_dir(root, current, out)
}

fn walk_dir(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("authors-once: {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("authors-once: {}: {e}", dir.display()))?;
        collect_nix_files(root, &entry.path(), out)?;
    }
    Ok(())
}

fn is_ignored_metadata_dir(name: &str) -> bool {
    matches!(name, ".git" | ".direnv" | ".jj" | ".hg" | ".svn" | "target")
}

fn target_is_nix(path: &Path) -> bool {
    fs::canonicalize(path)
        .ok()
        .and_then(|p| p.extension().and_then(|e| e.to_str()).map(str::to_owned))
        .is_some_and(|ext| ext == "nix")
}

fn normalize_rel(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    while let Some(rest) = s.strip_suffix('/') {
        s = rest.to_owned();
    }
    s
}
