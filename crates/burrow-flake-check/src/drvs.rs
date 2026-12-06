//! Derivation closure export/import for build-only legs.
//!
//! Hosted runner legs start with an empty `/nix/store` and evaluate nothing, so
//! the `plan` job exports the transitive `.drv` + `inputSrcs` closure of all
//! planned leg derivations (`nix-store --export`) alongside its SHA-256 digest.
//! Each leg verifies that digest before importing (`nix-store --import`) if any
//! of its assigned derivations are not already valid in the local store.
use super::*;
use crate::result::{LOG_STREAM_BUF_BYTES, sha256_file};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read as _;

/// Validate a 64-character lowercase hex SHA-256 digest (accepting an optional
/// `sha256:` prefix) and return the bare hex digest.
pub fn parse_sha256_digest<'a>(raw: &'a str, label: &str) -> Result<&'a str> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix("sha256:").unwrap_or(trimmed);
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(err(format!("invalid SHA-256 {label}: {raw:?}")));
    }
    Ok(hex)
}

/// Export the transitive derivation closure (`nix-store --query --requisites` +
/// `nix-store --export`) for `drvs` to `out_path`, returning its lowercase hex
/// SHA-256 digest. Returns `None` when `drvs` is empty.
pub fn export_drvs(drvs: &[String], out_path: &Path) -> Result<Option<String>> {
    let unique: BTreeSet<&str> = drvs.iter().map(String::as_str).collect();
    if unique.is_empty() {
        return Ok(None);
    }
    let mut req_cmd = cmd("nix-store", &["--query", "--requisites"]);
    for drv in &unique {
        req_cmd.arg(drv);
    }
    let req_bytes = checked(req_cmd)?;
    let requisites: Vec<String> = String::from_utf8(req_bytes)?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    if requisites.is_empty() {
        return Err(err("nix-store --query --requisites returned no paths"));
    }

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut export_cmd = cmd("nix-store", &["--export"]);
    for path in &requisites {
        export_cmd.arg(path);
    }
    export_cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = export_cmd.spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| err("nix-store --export: no stdout pipe"))?;
    let mut file = io::BufWriter::new(
        fs::File::create(out_path)
            .map_err(|e| err(format!("couldn't create {}: {e}", out_path.display())))?,
    );
    let mut hasher = Sha256::new();
    let mut buf = [0u8; LOG_STREAM_BUF_BYTES];
    loop {
        let n = stdout.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .map_err(|e| err(format!("couldn't write {}: {e}", out_path.display())))?;
    }
    file.flush()
        .map_err(|e| err(format!("couldn't flush {}: {e}", out_path.display())))?;
    let status = child.wait()?;
    if !status.success() {
        if let Some(mut stderr) = child.stderr.take() {
            let mut err_buf = Vec::new();
            let _ = stderr.read_to_end(&mut err_buf);
            let _ = io::stderr().write_all(&err_buf);
        }
        return Err(err(format!("nix-store --export failed: {status}")));
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(Some(digest))
}

fn all_valid(drvs: &[String]) -> Result<bool> {
    if drvs.is_empty() {
        return Ok(true);
    }
    let mut c = cmd("nix-store", &["--check-validity"]);
    for drv in drvs {
        c.arg(drv);
    }
    Ok(output(c)?.status.success())
}

/// Verify `archive_path` against `expected_digest`, then import its derivation
/// closure into the local Nix store if any path in `needed_drvs` is not already
/// valid. Returns `Ok(true)` if an import ran, `Ok(false)` if all derivations
/// were already present.
pub fn import_drvs(
    archive_path: &Path,
    expected_digest: &str,
    needed_drvs: &[String],
) -> Result<bool> {
    let want = parse_sha256_digest(expected_digest, "drvs digest")?;
    let actual = sha256_file(archive_path)?;
    if actual != want {
        return Err(err(format!(
            "drvs archive digest mismatch: expected {want}, got {actual}"
        )));
    }
    if all_valid(needed_drvs)? {
        return Ok(false);
    }
    let file = fs::File::open(archive_path)
        .map_err(|e| err(format!("couldn't read {}: {e}", archive_path.display())))?;
    let mut import_cmd = cmd("nix-store", &["--import"]);
    import_cmd
        .stdin(Stdio::from(file))
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let o = output(import_cmd)?;
    if !o.status.success() {
        io::stderr().write_all(&o.stderr)?;
        return Err(err(format!("nix-store --import failed: {}", o.status)));
    }
    if !all_valid(needed_drvs)? {
        return Err(err(
            "imported drvs archive did not populate all assigned derivations",
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_or_mismatched_drvs_digest() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("drvs.export");
        fs::write(&archive, b"fake export").unwrap();
        let bad_fmt = import_drvs(&archive, "not-a-digest", &[]).unwrap_err();
        assert!(bad_fmt.to_string().contains("invalid SHA-256"), "{bad_fmt}");

        let wrong = "0".repeat(64);
        let mismatch = import_drvs(&archive, &wrong, &[]).unwrap_err();
        assert!(
            mismatch
                .to_string()
                .contains("drvs archive digest mismatch"),
            "{mismatch}"
        );

        let actual = sha256_file(&archive).unwrap();
        // With empty needed_drvs and matching digest (with or without prefix), succeeds without importing.
        assert!(!import_drvs(&archive, &actual, &[]).unwrap());
        assert!(!import_drvs(&archive, &format!("sha256:{actual}"), &[]).unwrap());
    }
}
