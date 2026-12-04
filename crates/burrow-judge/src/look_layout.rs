//! Look folder layout (`lay`), mirror git helper, and reported CI inspection
//! for [`crate::look`].
use crate::Config;
use crate::look::{ANSWER, BASE, DIFF, HEAD, SPEC, Spec};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

/// What GitHub reports of CI on `repo`'s head `head`, as Conary's flow
/// counts it (`flow::ci`): each check run but the judge's own, and each
/// status but the steward's `review-settled`, the train's and one of the
/// flow's proofs', with who posted it (anyone who can push can post one).
pub(crate) fn reported(
    source: &dyn conary_github::flow::Read,
    flow: &conary_github::flow::Config,
    repo: &str,
    head: &str,
) -> Result<Vec<String>, String> {
    let runs = source
        .check_runs(repo, head)
        .map_err(|e| format!("{head}'s check runs: {e}"))?;
    let statuses = source
        .statuses(repo, head)
        .map_err(|e| format!("{head}'s statuses: {e}"))?;
    let runs = runs
        .into_iter()
        .filter(|r| r.name != crate::producer::CHECK)
        .map(|r| format!("{}: {}", r.name, r.conclusion.unwrap_or(r.status)));
    let not_ci = |context: &str| {
        let context = context.to_lowercase();
        context == "review-settled"
            || context == conary_github::train::CONTEXT
            || flow
                .settings
                .proofs
                .keys()
                .any(|p| p.eq_ignore_ascii_case(&context))
    };
    let statuses = statuses
        .into_iter()
        .filter(|s| !not_ci(&s.context))
        .map(|s| {
            let by = s.creator.map_or("no one GitHub names".into(), |u| u.login);
            format!("{}: {} (a status, posted by {by})", s.context, s.state)
        });
    Ok(runs.chain(statuses).collect())
}

/// git with `args`: what it printed, or why it failed.
pub(crate) fn git(program: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.iter()
                .find(|a| !a.starts_with('-') && !a.contains('/'))
                .copied()
                .unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Look `id`'s folder, laid out for it from `repo`'s mirror: its spec, the
/// head and the base checked out, the diff from their merge base to the
/// head, and an empty answer, the one file the look may write. The rest is
/// the producer's, which the look's user, in its group, only reads.
pub fn lay(
    cfg: &Config,
    id: &str,
    repo: &str,
    head: &str,
    base: &str,
    spec: &Spec,
) -> Result<(), String> {
    let dir = cfg.look(id);
    let at = |e: std::io::Error, path: &Path| format!("{}: {e}", path.display());
    fs::DirBuilder::new()
        .mode(0o750)
        .create(&dir)
        .map_err(|e| at(e, &dir))?;
    let path = dir.join(SPEC);
    fs::write(&path, serde_json::to_vec(spec).map_err(|e| e.to_string())?)
        .and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(0o640)))
        .map_err(|e| at(e, &path))?;
    let mirror = cfg.mirror(repo).to_string_lossy().into_owned();
    for (name, commit) in [(HEAD, head), (BASE, base)] {
        let tree = dir.join(name);
        fs::DirBuilder::new()
            .mode(0o750)
            .create(&tree)
            .map_err(|e| at(e, &tree))?;
        // An index of its own, so looks at once don't share the mirror's.
        let index = dir.join(format!(".{name}.index"));
        let out = Command::new(&cfg.git)
            .arg("--git-dir")
            .arg(&mirror)
            .arg("--work-tree")
            .arg(&tree)
            // A link is checked out as a file holding where it points: the
            // look reads the head's text, never what a link in it names.
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.symlinks=false",
            ])
            .args(["checkout", "-q", "-f"])
            .arg(commit)
            .args(["--", "."])
            .env("GIT_INDEX_FILE", &index)
            // LFS files stay their pointers: the look judges text, and the
            // mirror, fetched by URL, names no endpoint for LFS to fetch
            // their objects from.
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("git: {e}"))?;
        let _ = fs::remove_file(&index);
        if !out.status.success() {
            return Err(format!(
                "{commit} checked out: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    let diff = git(
        &cfg.git,
        &[
            "--git-dir",
            &mirror,
            "diff",
            "--no-color",
            "--no-ext-diff",
            &format!("{base}...{head}"),
        ],
    )?;
    let path = dir.join(DIFF);
    fs::write(&path, diff)
        .and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(0o640)))
        .map_err(|e| at(e, &path))?;
    let path = dir.join(ANSWER);
    fs::write(&path, b"")
        .and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(0o660)))
        .map_err(|e| at(e, &path))?;
    Ok(())
}
