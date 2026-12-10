//! Pin files regenerated onto HOST-update's bump commits before VM tests run
//! (`burrow.updates.pins`). When an upstream bump moves a pinned surface, the
//! bump PR carries the exact regenerated pin diff rather than failing pin checks
//! and looping on the merge train.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::dispatch::settled;
use crate::run::{End, Run, Step};
use crate::running::{self, Build};
use crate::{Broke, Config};

/// Validates all configured pin entries in `cfg`.
pub fn validate_config(cfg: &Config) -> Result<(), String> {
    for (rel_path, output) in &cfg.pins {
        validate_entry(rel_path, output, cfg.manifest.as_deref())?;
    }
    Ok(())
}

/// Validates one `(rel_path, output)` pin entry against the same rules enforced
/// by `modules/updates/pins.nix` so invalid configs fail closed.
pub fn validate_entry(rel_path: &str, output: &str, manifest: Option<&str>) -> Result<(), String> {
    let bad_path = rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.chars().any(char::is_control)
        || rel_path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == ".." || seg == ".git")
        || rel_path == "flake.lock"
        || manifest == Some(rel_path);
    if bad_path {
        return Err(format!("invalid pin path {rel_path:?}"));
    }
    let bad_output = output.is_empty()
        || output.starts_with('-')
        || output
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '#');
    if bad_output {
        return Err(format!(
            "invalid pin output attribute {output:?} for {rel_path:?}"
        ));
    }
    Ok(())
}

/// Commit body line recording regenerated pin paths, when any changed.
pub(crate) fn regenerated_line(pins: &[String]) -> Option<String> {
    (!pins.is_empty()).then(|| format!("Regenerated pins: {}.", pins.join(", ")))
}

/// Parses `nix build --json` output into one built store path per target
/// argument, preserving argument order and rejecting multi-output mismatches.
///
/// Nix 2.34 emits duplicate entries in a quadratic pattern when `m >= 2`
/// passed targets resolve to the exact same derivation/path (`m` copies at each
/// of the `m` positions, totaling `m^2`). This normalizes those runs back to
/// one path per passed target.
pub(crate) fn parse_built_paths(stdout: &str, expected: usize) -> Result<Vec<PathBuf>, String> {
    let entries: Vec<Value> =
        serde_json::from_str(stdout).map_err(|e| format!("nix build --json: {e}"))?;
    let mut raw = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            Value::String(s) if !s.is_empty() => raw.push(PathBuf::from(s)),
            Value::Object(obj) => {
                let Some(outputs) = obj.get("outputs").and_then(Value::as_object) else {
                    return Err("nix build --json: missing outputs object".into());
                };
                if outputs.len() != 1 {
                    return Err(format!(
                        "nix build --json: expected 1 output per pin target, got {}",
                        outputs.len()
                    ));
                }
                let Some(path) = outputs.values().next().and_then(Value::as_str) else {
                    return Err("nix build --json: output path is not a string".into());
                };
                if path.is_empty() {
                    return Err("nix build --json: empty output path".into());
                }
                raw.push(PathBuf::from(path));
            }
            _ => return Err("nix build --json: unexpected output entry".into()),
        }
    }
    if expected == 0 {
        return if raw.is_empty() {
            Ok(Vec::new())
        } else {
            Err(format!("expected 0 pin outputs, got {}", raw.len()))
        };
    }
    if raw.len() == expected {
        return Ok(raw);
    }
    if raw.len() > expected {
        let mut counts: BTreeMap<&PathBuf, usize> = BTreeMap::new();
        for p in &raw {
            *counts.entry(p).or_default() += 1;
        }
        let mut mult: BTreeMap<&PathBuf, usize> = BTreeMap::new();
        let mut total_m = 0usize;
        for (p, c) in counts {
            let m = c.isqrt();
            if m == 0 || m * m != c {
                return Err(format!(
                    "expected {expected} pin outputs, got {} (non-square duplicate count {c})",
                    raw.len()
                ));
            }
            mult.insert(p, m);
            total_m += m;
        }
        if total_m == expected {
            let mut normalized = Vec::with_capacity(expected);
            let mut i = 0;
            while i < raw.len() {
                let p = &raw[i];
                let mut run_len = 1;
                while i + run_len < raw.len() && &raw[i + run_len] == p {
                    run_len += 1;
                }
                let m = mult[p];
                if run_len % m != 0 {
                    return Err(format!(
                        "expected {expected} pin outputs, got inconsistent duplicate run ({run_len} vs {m})"
                    ));
                }
                for _ in 0..(run_len / m) {
                    normalized.push(p.clone());
                }
                i += run_len;
            }
            if normalized.len() == expected {
                return Ok(normalized);
            }
        }
    }
    Err(format!(
        "expected {expected} pin build output(s), got {}",
        raw.len()
    ))
}

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct BuiltPin {
    rel_path: String,
    built_path: PathBuf,
    bytes: Vec<u8>,
}

fn links_dir(work: &Path) -> PathBuf {
    let mut p = work.as_os_str().to_os_string();
    p.push(".pins");
    p.into()
}

impl Run<'_> {
    /// Rebuilds configured `burrow.updates.pins` onto a bump commit before VM
    /// tests run. Bare `main` (`!self.changed`) is never rewritten.
    pub(crate) fn regenerate_pins(&mut self) -> Step {
        if !self.changed || self.cfg.pins.is_empty() {
            return Ok(());
        }
        let cfg = self.cfg;
        validate_config(cfg).map_err(Broke)?;
        self.still_main()?;
        let head = self.git(&["rev-parse", "HEAD"])?;

        let (resolved, cleanup) = self.build_pins(&head)?;
        let changed_pins = install_changed_pins(cfg, resolved)?;
        drop(cleanup);

        if !changed_pins.is_empty() {
            self.amend_with_pins(changed_pins)?;
        }
        settled(cfg, "pins", "Pins regenerated cleanly.");
        Ok(())
    }

    fn build_pins(&self, head: &str) -> Result<(Vec<BuiltPin>, Cleanup), End> {
        let cfg = self.cfg;
        let unique_outputs: Vec<String> = cfg
            .pins
            .values()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let dir = links_dir(&cfg.work);
        let _ = fs::remove_dir_all(&dir);
        let made = Command::new(&cfg.tools.install)
            .args(["-d", "-o", &cfg.user, "-g", &cfg.group])
            .arg(&dir)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return Err(Broke(format!("{}: couldn't be made", dir.display())).into());
        }
        let cleanup = Cleanup(dir.clone());

        let log_path = cfg.state.join("logs/pins.log");
        let log = File::create(&log_path).map_err(|e| Broke(format!("logs/pins.log: {e}")))?;
        let out_link = dir.join("pin");
        let out_link_s = out_link.to_string_lossy().into_owned();
        let refs: Vec<String> = unique_outputs
            .iter()
            .map(|out| format!("git+file://{}?rev={head}#{out}", cfg.work.display()))
            .collect();
        let mut args = vec!["build", "-L", "--out-link", &out_link_s, "--json"];
        for r in &refs {
            args.push(r.as_str());
        }
        let stdout = match running::run_nix_stdout(cfg, Some(self.limit), log, &args) {
            Ok(stdout) => stdout,
            Err(ran) => {
                self.still_main()?;
                if ran == running::Ran::Stopped {
                    return Err(End::Interrupted(running::STOPPED.into()));
                }
                if running::daemon_lost(&log_path) {
                    return Err(End::Interrupted("nix-daemon disconnected".into()));
                }
                return Err(self.pins_failed(head, &log_path, "nix build failed")?);
            }
        };

        let resolved = match self.read_and_validate_pins(&stdout, &unique_outputs) {
            Ok(resolved) => resolved,
            Err(why) => {
                append_log(&log_path, &why);
                self.still_main()?;
                return Err(self.pins_failed(head, &log_path, &why)?);
            }
        };
        Ok((resolved, cleanup))
    }

    fn amend_with_pins(&mut self, changed_pins: Vec<String>) -> Step {
        let cfg = self.cfg;
        let mut add_args = vec!["add", "--"];
        for p in &changed_pins {
            add_args.push(p.as_str());
        }
        self.git(&add_args)?;
        self.regenerated_pins = changed_pins;
        let what = self.what()?;
        let line = regenerated_line(&self.regenerated_pins).unwrap_or_default();
        self.git(&[
            "commit",
            "-q",
            "--amend",
            "-m",
            &format!("deps: update {what}"),
            "-m",
            &format!(
                "Pushed by {} after the build and the VM tests passed.\n\n{line}",
                cfg.update
            ),
        ])?;
        if cfg.train.is_none() {
            match running::build_checked_in(cfg, Some(self.limit)) {
                Build::Ok(new) => self.new = new,
                Build::DaemonLost => {
                    return Err(End::Interrupted("nix-daemon disconnected".into()));
                }
                Build::Stopped => return Err(End::Interrupted(running::STOPPED.into())),
                Build::Failed => {
                    self.still_main()?;
                    let amended = self.git(&["rev-parse", "HEAD"])?;
                    return Err(self.pins_failed(
                        &amended,
                        &cfg.state.join("logs/build.log"),
                        "system no longer builds after pin regeneration",
                    )?);
                }
            }
        }
        Ok(())
    }

    fn read_and_validate_pins(
        &self,
        stdout: &str,
        unique_outputs: &[String],
    ) -> Result<Vec<BuiltPin>, String> {
        let paths = parse_built_paths(stdout, unique_outputs.len())?;
        let by_output: BTreeMap<&str, PathBuf> = unique_outputs
            .iter()
            .map(String::as_str)
            .zip(paths)
            .collect();

        let mut resolved = Vec::with_capacity(self.cfg.pins.len());
        for (rel_path, output) in &self.cfg.pins {
            let built_path = by_output[output.as_str()].clone();
            let meta = fs::symlink_metadata(&built_path)
                .map_err(|e| format!("{output} ({}): {e}", built_path.display()))?;
            if !meta.file_type().is_file() {
                return Err(format!(
                    "{output} ({}) is not a regular file",
                    built_path.display()
                ));
            }
            let mut ancestor = self.cfg.work.clone();
            if let Some(parent) = Path::new(rel_path).parent() {
                for comp in parent.components() {
                    ancestor.push(comp);
                    if let Ok(m) = fs::symlink_metadata(&ancestor)
                        && !m.file_type().is_dir()
                    {
                        return Err(format!(
                            "pin destination parent for {rel_path} is not a directory"
                        ));
                    }
                }
            }
            let dst = self.cfg.work.join(rel_path);
            if fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_dir()) {
                return Err(format!("pin destination {rel_path} is a directory"));
            }
            let bytes = fs::read(&built_path)
                .map_err(|e| format!("{output} ({}): {e}", built_path.display()))?;
            resolved.push(BuiltPin {
                rel_path: rel_path.clone(),
                built_path,
                bytes,
            });
        }
        Ok(resolved)
    }

    fn pins_failed(&self, head: &str, log: &Path, why: &str) -> Result<End, Broke> {
        let what = self.what()?;
        let ended = self.verdict(&format!("pin regeneration failed for {what}: {why}"));
        let of: Vec<String> = self
            .inputs
            .iter()
            .filter(|i| self.changed && !self.failed.contains(i))
            .cloned()
            .collect();
        self.dispatch_of(
            "pins",
            &of,
            &format!(
                "{}: regenerating configured pins failed on top of main for {what} ({why}). The log is {}; the tree is {} at {head} (don't edit there, it's reset every run). Fix it. {}",
                self.cfg.update,
                log.display(),
                self.cfg.work.display(),
                self.rules
            ),
        );
        Ok(ended)
    }
}

fn install_changed_pins(cfg: &Config, resolved: Vec<BuiltPin>) -> Result<Vec<String>, Broke> {
    let mut changed_pins = Vec::new();
    for BuiltPin {
        rel_path,
        built_path,
        bytes,
    } in resolved
    {
        let dst = cfg.work.join(&rel_path);
        let unchanged = fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_file())
            && fs::read(&dst).ok().as_deref() == Some(bytes.as_slice());
        if unchanged {
            continue;
        }
        if let Some(parent) = dst.parent()
            && !parent.exists()
        {
            let parent_ok = Command::new(&cfg.tools.install)
                .args(["-d", "-o", &cfg.user, "-g", &cfg.group])
                .arg(parent)
                .status()
                .is_ok_and(|s| s.success());
            if !parent_ok {
                return Err(Broke(format!("{}: couldn't be made", parent.display())));
            }
        }
        if fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_symlink()) {
            let _ = fs::remove_file(&dst);
        }
        let installed = Command::new(&cfg.tools.install)
            .args(["-D", "-o", &cfg.user, "-g", &cfg.group, "-m", "644"])
            .arg(&built_path)
            .arg(&dst)
            .status()
            .is_ok_and(|s| s.success());
        if !installed {
            return Err(Broke(format!("install {rel_path}: failed")));
        }
        changed_pins.push(rel_path);
    }
    Ok(changed_pins)
}

fn append_log(log: &Path, line: &str) {
    if let Ok(mut f) = OpenOptions::new().append(true).create(true).open(log) {
        let _ = writeln!(f, "error: {line}");
    }
}

#[cfg(test)]
#[path = "pins_tests.rs"]
mod tests;
