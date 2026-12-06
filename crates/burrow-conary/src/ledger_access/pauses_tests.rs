use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

fn me() -> Owner {
    Owner {
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
    }
}

fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

struct GuardTemp(tempfile::TempDir);

impl Drop for GuardTemp {
    fn drop(&mut self) {
        // Restore write bits so TempDir::drop can clean up read-only 0500/0400 trees.
        let mut todo = vec![self.0.path().to_path_buf()];
        while let Some(path) = todo.pop() {
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                burrow_test::permissions(&path, 0o700);
                if let Ok(entries) = std::fs::read_dir(&path) {
                    for entry in entries.flatten() {
                        todo.push(entry.path());
                    }
                }
            } else if !meta.file_type().is_symlink() {
                burrow_test::permissions(&path, 0o600);
            }
        }
    }
}

fn sandbox() -> (GuardTemp, PathBuf, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    let dst_parent = root.join("door");
    let outside = root.join("secret");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&dst_parent).unwrap();
    burrow_test::permissions(&dst_parent, 0o710);
    std::fs::write(&outside, "secret").unwrap();
    let dst = dst_parent.join("pauses");
    (GuardTemp(dir), src, dst, outside)
}

#[test]
fn fresh_src_without_flow_dir_produces_empty_flow_dir() {
    let (_g, src, dst, _outside) = sandbox();
    mirror(&src, &dst, me(), uid()).unwrap();
    assert_eq!(mode(&dst), 0o500);
    assert_eq!(mode(&dst.join("flow")), 0o500);
    assert_eq!(std::fs::read_dir(dst.join("flow")).unwrap().count(), 0);
}

#[test]
fn copies_only_pauses_and_leaves_out_records_and_locks() {
    let (_g, src, dst, _outside) = sandbox();
    let flow = src.join("flow");
    let paused = flow.join("sam/paused");
    let active = flow.join("sam/active");
    std::fs::create_dir_all(&paused).unwrap();
    std::fs::create_dir_all(&active).unwrap();
    std::fs::write(flow.join("machine.pause"), r#"{"scope":"machine"}"#).unwrap();
    std::fs::write(paused.join("pause"), r#"{"scope":"repository"}"#).unwrap();
    std::fs::write(paused.join("5.json"), r#"{"memory":{}}"#).unwrap();
    std::fs::write(paused.join("open"), r#"{"prs":[5]}"#).unwrap();
    std::fs::write(paused.join("lock"), "").unwrap();
    std::fs::write(active.join("6.json"), r#"{"memory":{}}"#).unwrap();
    std::fs::write(src.join("events.json"), "[]").unwrap();

    mirror(&src, &dst, me(), uid()).unwrap();

    assert_eq!(
        std::fs::read_to_string(dst.join("flow/machine.pause")).unwrap(),
        r#"{"scope":"machine"}"#
    );
    assert_eq!(
        std::fs::read_to_string(dst.join("flow/sam/paused/pause")).unwrap(),
        r#"{"scope":"repository"}"#
    );
    assert_eq!(mode(&dst.join("flow/machine.pause")), 0o400);
    assert_eq!(mode(&dst.join("flow/sam/paused/pause")), 0o400);
    assert_eq!(mode(&dst.join("flow/sam/paused")), 0o500);
    assert_eq!(mode(&dst.join("flow/sam")), 0o500);
    assert!(!dst.join("flow/sam/paused/5.json").exists());
    assert!(!dst.join("flow/sam/paused/open").exists());
    assert!(!dst.join("flow/sam/paused/lock").exists());
    assert!(!dst.join("flow/sam/active").exists());
    assert!(!dst.join("events.json").exists());
}

#[test]
fn rerun_drops_removed_pause_from_readonly_snapshot() {
    let (_g, src, dst, _outside) = sandbox();
    let repo = src.join("flow/sam/plain");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(src.join("flow/machine.pause"), r#"{"scope":"machine"}"#).unwrap();
    std::fs::write(repo.join("pause"), r#"{"scope":"repository"}"#).unwrap();

    mirror(&src, &dst, me(), uid()).unwrap();
    assert!(dst.join("flow/machine.pause").exists());
    assert!(dst.join("flow/sam/plain/pause").exists());

    std::fs::remove_file(src.join("flow/machine.pause")).unwrap();
    std::fs::remove_file(repo.join("pause")).unwrap();

    mirror(&src, &dst, me(), uid()).unwrap();
    assert!(!dst.join("flow/machine.pause").exists());
    assert!(!dst.join("flow/sam/plain").exists());
    assert!(!dst.join("flow/sam").exists());
    assert!(!dst.parent().unwrap().join(".burrow-flow-pauses").exists());
}

#[test]
fn refuses_symlinks_anywhere_in_pause_tree() {
    let (_g, src, dst, outside) = sandbox();
    let outside_dir = src.parent().unwrap().join("outside-dir");
    std::fs::create_dir(&outside_dir).unwrap();

    // Symlink at flow/
    symlink(&outside_dir, src.join("flow")).unwrap();
    let err = mirror(&src, &dst, me(), uid()).unwrap_err();
    assert!(err.contains("not a directory"), "{err}");
    std::fs::remove_file(src.join("flow")).unwrap();

    // Symlink at flow/machine.pause
    std::fs::create_dir(src.join("flow")).unwrap();
    symlink(&outside, src.join("flow/machine.pause")).unwrap();
    let err = mirror(&src, &dst, me(), uid()).unwrap_err();
    assert!(err.contains("a link"), "{err}");
    std::fs::remove_file(src.join("flow/machine.pause")).unwrap();

    // Symlink at flow/<owner>
    symlink(&outside_dir, src.join("flow/sam")).unwrap();
    let err = mirror(&src, &dst, me(), uid()).unwrap_err();
    assert!(err.contains("a link"), "{err}");
    std::fs::remove_file(src.join("flow/sam")).unwrap();

    // Symlink at flow/<owner>/<repo>
    std::fs::create_dir(src.join("flow/sam")).unwrap();
    symlink(&outside_dir, src.join("flow/sam/plain")).unwrap();
    let err = mirror(&src, &dst, me(), uid()).unwrap_err();
    assert!(err.contains("a link"), "{err}");
    std::fs::remove_file(src.join("flow/sam/plain")).unwrap();

    // Symlink at flow/<owner>/<repo>/pause
    std::fs::create_dir(src.join("flow/sam/plain")).unwrap();
    symlink(&outside, src.join("flow/sam/plain/pause")).unwrap();
    let err = mirror(&src, &dst, me(), uid()).unwrap_err();
    assert!(err.contains("a link"), "{err}");
    assert!(!dst.exists());
    assert!(!dst.parent().unwrap().join(".burrow-flow-pauses").exists());
}

#[test]
fn refuses_hardlinked_or_oversized_pause_and_unsafe_paths() {
    let (_g, src, dst, outside) = sandbox();
    let repo = src.join("flow/sam/plain");
    std::fs::create_dir_all(&repo).unwrap();

    // Hardlink at repo pause
    std::fs::hard_link(&outside, repo.join("pause")).unwrap();
    let err = mirror(&src, &dst, me(), uid()).unwrap_err();
    assert!(err.contains("linked from elsewhere"), "{err}");
    std::fs::remove_file(repo.join("pause")).unwrap();

    // Oversized pause (> 64 KiB)
    std::fs::write(
        repo.join("pause"),
        vec![b'a'; (MAX_PAUSE_BYTES + 1) as usize],
    )
    .unwrap();
    let err = mirror(&src, &dst, me(), uid()).unwrap_err();
    assert!(err.contains("exceeds pause file size limit"), "{err}");
    std::fs::remove_file(repo.join("pause")).unwrap();

    // Missing src
    let err = mirror(&src.join("missing"), &dst, me(), uid()).unwrap_err();
    assert!(err.contains("missing"), "{err}");

    // Group- or world-writable dst parent
    burrow_test::permissions(dst.parent().unwrap(), 0o770);
    let err = mirror(&src, &dst, me(), uid()).unwrap_err();
    assert!(err.contains("writable by group or others"), "{err}");
}
