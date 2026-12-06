//! A read-only snapshot of Conary's flow pause files (`machine.pause` and
//! `<owner>/<repo>/pause`), mirrored for `burrow-ledger-door` (`modules/ledger.nix`):
//! the flow keeps its mutable state private to `controllerUser`, while
//! `cn undo` (run by `burrow.user`) only needs the pause files and must refuse
//! to run when either a pause is present or the pause directory cannot be read.
//!
//! Runs as root (`ExecStartPre=+...`) before `burrow-ledger-door`, pinning
//! every directory and file descriptor with `O_NOFOLLOW`, rejecting symlinks,
//! hardlinks, unexpected owners, and oversized files, and never copying PR
//! records or locks (`5.json`, `open`, `lock`, `events.json`).

use rustix::fs::{self, FileType, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use std::ffi::{CStr, OsStr};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::ledger_access::flow::{Owner, dir_flags, own, own_file, place, remove};

/// Where the snapshot is staged beside `dst` until it is whole.
const STAGING: &CStr = c".burrow-flow-pauses";

/// Upper bound on a serialized `Pause` JSON file (Conary writes a few hundred
/// bytes).
const MAX_PAUSE_BYTES: u64 = 64 * 1024;

fn fail(what: &str, err: Errno) -> String {
    format!("{what}: {err}")
}

fn check_owner(fd: &OwnedFd, expected_uid: u32, what: &str) -> Result<(), String> {
    let st = fs::fstat(fd).map_err(|e| fail(what, e))?;
    if st.st_uid != expected_uid {
        return Err(format!("{what}: unexpected owner"));
    }
    Ok(())
}

/// Mirror only `flow/machine.pause` and `flow/<owner>/<repo>/pause` from
/// `src` (owned by `controller_uid`) into `dst` (readable only by `reader`).
pub fn mirror(src: &Path, dst: &Path, reader: Owner, controller_uid: u32) -> Result<(), String> {
    let dst_shown = dst.display().to_string();
    let (dp, dn) = match place(dst).map_err(|e| e.to_string())? {
        Some(p) => p,
        None => return Err(format!("{dst_shown}: parent directory isn't there")),
    };
    let parent_st = fs::fstat(&dp).map_err(|e| fail(&dst_shown, e))?;
    let us = Owner {
        uid: rustix::process::geteuid().as_raw(),
        gid: rustix::process::getegid().as_raw(),
    };
    if parent_st.st_uid != us.uid {
        return Err(format!(
            "{dst_shown}: parent directory has unexpected owner"
        ));
    }
    if parent_st.st_mode & 0o022 != 0 {
        return Err(format!(
            "{dst_shown}: parent directory is writable by group or others"
        ));
    }

    let src_shown = src.display().to_string();
    let src_fd = fs::open(src, dir_flags(), Mode::empty()).map_err(|e| fail(&src_shown, e))?;
    check_owner(&src_fd, controller_uid, &src_shown)?;

    match remove(&dp, STAGING) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(fail(&dst_shown, e)),
    }
    fs::mkdirat(&dp, STAGING, Mode::from_raw_mode(0o700)).map_err(|e| fail(&dst_shown, e))?;
    let result = build_staged(&dp, &src_fd, src, reader, controller_uid, us, &dst_shown);
    if result.is_err() {
        let _ = remove(&dp, STAGING);
        return result;
    }
    place_staged(&dp, &dn, &dst_shown)
}

fn build_staged(
    dp: &OwnedFd,
    src_fd: &OwnedFd,
    src_path: &Path,
    reader: Owner,
    controller_uid: u32,
    us: Owner,
    dst_shown: &str,
) -> Result<(), String> {
    let staged =
        fs::openat(dp, STAGING, dir_flags(), Mode::empty()).map_err(|e| fail(dst_shown, e))?;
    own(&staged, us, 0o700).map_err(|e| fail(dst_shown, e))?;
    let dst_flow = make_dir(&staged, c"flow", us, dst_shown)?;
    copy_flow(src_fd, &dst_flow, src_path, reader, controller_uid)?;
    own(&dst_flow, reader, 0o500).map_err(|e| fail(dst_shown, e))?;
    fs::fsync(&dst_flow).map_err(|e| fail(dst_shown, e))?;
    own(&staged, reader, 0o500).map_err(|e| fail(dst_shown, e))?;
    fs::fsync(&staged).map_err(|e| fail(dst_shown, e))
}

fn place_staged(dp: &OwnedFd, dn: &CStr, dst_shown: &str) -> Result<(), String> {
    match fs::renameat_with(dp, STAGING, dp, dn, RenameFlags::NOREPLACE) {
        Ok(()) => {}
        Err(Errno::EXIST) => {
            fs::renameat_with(dp, STAGING, dp, dn, RenameFlags::EXCHANGE)
                .map_err(|e| fail(dst_shown, e))?;
            remove(dp, STAGING).map_err(|e| fail(dst_shown, e))?;
        }
        Err(e) => {
            let _ = remove(dp, STAGING);
            return Err(fail(dst_shown, e));
        }
    }
    fs::fsync(dp).map_err(|e| fail(dst_shown, e))
}

fn make_dir(parent: &OwnedFd, name: &CStr, owner: Owner, label: &str) -> Result<OwnedFd, String> {
    fs::mkdirat(parent, name, Mode::from_raw_mode(0o700)).map_err(|e| fail(label, e))?;
    let dir = fs::openat(parent, name, dir_flags(), Mode::empty()).map_err(|e| fail(label, e))?;
    own(&dir, owner, 0o700).map_err(|e| fail(label, e))?;
    Ok(dir)
}

fn copy_flow(
    src_fd: &OwnedFd,
    dst_flow: &OwnedFd,
    src_path: &Path,
    reader: Owner,
    controller_uid: u32,
) -> Result<(), String> {
    let flow_path = src_path.join("flow");
    let flow_shown = flow_path.display().to_string();
    let src_flow = match fs::openat(src_fd, c"flow", dir_flags(), Mode::empty()) {
        Ok(d) => d,
        Err(Errno::NOENT) => return Ok(()),
        Err(Errno::LOOP | Errno::NOTDIR) => return Err(format!("{flow_shown}: not a directory")),
        Err(e) => return Err(fail(&flow_shown, e)),
    };
    check_owner(&src_flow, controller_uid, &flow_shown)?;

    let entries = fs::Dir::read_from(&src_flow).map_err(|e| fail(&flow_shown, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| fail(&flow_shown, e))?;
        let name = entry.file_name().to_owned();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let child_path = flow_path.join(OsStr::from_bytes(name.to_bytes()));
        let child_shown = child_path.display().to_string();
        if name.as_c_str() == c"machine.pause" {
            let _ = copy_pause(
                &src_flow,
                &name,
                dst_flow,
                reader,
                controller_uid,
                &child_shown,
            )?;
            continue;
        }
        let Some(owner_src) = open_pinned_dir(&src_flow, &name, controller_uid, &child_shown)?
        else {
            continue;
        };
        copy_owner(
            &owner_src,
            &name,
            dst_flow,
            &child_path,
            reader,
            controller_uid,
        )?;
    }
    Ok(())
}

fn copy_owner(
    owner_src: &OwnedFd,
    owner_name: &CStr,
    dst_flow: &OwnedFd,
    owner_path: &Path,
    reader: Owner,
    controller_uid: u32,
) -> Result<(), String> {
    let owner_shown = owner_path.display().to_string();
    let mut dst_owner: Option<OwnedFd> = None;
    let us = Owner {
        uid: rustix::process::geteuid().as_raw(),
        gid: rustix::process::getegid().as_raw(),
    };
    let entries = fs::Dir::read_from(owner_src).map_err(|e| fail(&owner_shown, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| fail(&owner_shown, e))?;
        let repo_name = entry.file_name().to_owned();
        if matches!(repo_name.to_bytes(), b"." | b"..") {
            continue;
        }
        let repo_path = owner_path.join(OsStr::from_bytes(repo_name.to_bytes()));
        let repo_shown = repo_path.display().to_string();
        let Some(repo_src) = open_pinned_dir(owner_src, &repo_name, controller_uid, &repo_shown)?
        else {
            continue;
        };
        let pause_shown = repo_path.join("pause").display().to_string();
        let Some(bytes) = read_pause(&repo_src, c"pause", controller_uid, &pause_shown)? else {
            continue;
        };
        let owner_dir = match dst_owner {
            Some(ref mut d) => d,
            None => dst_owner.insert(make_dir(dst_flow, owner_name, us, &owner_shown)?),
        };
        let dst_repo = make_dir(owner_dir, &repo_name, us, &repo_shown)?;
        write_pause(&dst_repo, c"pause", &bytes, reader, &pause_shown)?;
        own(&dst_repo, reader, 0o500).map_err(|e| fail(&repo_shown, e))?;
        fs::fsync(&dst_repo).map_err(|e| fail(&repo_shown, e))?;
    }
    if let Some(d) = dst_owner {
        own(&d, reader, 0o500).map_err(|e| fail(&owner_shown, e))?;
        fs::fsync(&d).map_err(|e| fail(&owner_shown, e))?;
    }
    Ok(())
}

fn open_pinned_dir(
    parent: &OwnedFd,
    name: &CStr,
    controller_uid: u32,
    shown: &str,
) -> Result<Option<OwnedFd>, String> {
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let p = match fs::openat(parent, name, flags, Mode::empty()) {
        Ok(p) => p,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(fail(shown, e)),
    };
    let st = fs::fstat(&p).map_err(|e| fail(shown, e))?;
    match FileType::from_raw_mode(st.st_mode) {
        FileType::Symlink => return Err(format!("{shown}: a link")),
        FileType::Directory => {}
        _ => return Ok(None),
    }
    if st.st_uid != controller_uid {
        return Err(format!("{shown}: unexpected owner"));
    }
    let dir = fs::openat(&p, c".", dir_flags(), Mode::empty()).map_err(|e| fail(shown, e))?;
    check_owner(&dir, controller_uid, shown)?;
    Ok(Some(dir))
}

fn copy_pause(
    src_dir: &OwnedFd,
    name: &CStr,
    dst_dir: &OwnedFd,
    reader: Owner,
    controller_uid: u32,
    shown: &str,
) -> Result<bool, String> {
    let Some(bytes) = read_pause(src_dir, name, controller_uid, shown)? else {
        return Ok(false);
    };
    write_pause(dst_dir, name, &bytes, reader, shown)?;
    Ok(true)
}

fn read_pause(
    dir: &OwnedFd,
    name: &CStr,
    controller_uid: u32,
    shown: &str,
) -> Result<Option<Vec<u8>>, String> {
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = match fs::openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(format!("{shown}: a link")),
        Err(Errno::NXIO) => return Err(format!("{shown}: not a regular file")),
        Err(e) => return Err(fail(shown, e)),
    };
    let st = fs::fstat(&fd).map_err(|e| fail(shown, e))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(format!("{shown}: not a regular file"));
    }
    if st.st_nlink != 1 {
        return Err(format!("{shown}: a file linked from elsewhere too"));
    }
    if st.st_uid != controller_uid {
        return Err(format!("{shown}: unexpected owner"));
    }
    if st.st_size < 0 || (st.st_size as u64) > MAX_PAUSE_BYTES {
        return Err(format!("{shown}: exceeds pause file size limit"));
    }
    let mut buf = Vec::new();
    let from = std::fs::File::from(fd);
    from.take(MAX_PAUSE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{shown}: {e}"))?;
    if (buf.len() as u64) > MAX_PAUSE_BYTES {
        return Err(format!("{shown}: exceeds pause file size limit"));
    }
    Ok(Some(buf))
}

fn write_pause(
    dst_dir: &OwnedFd,
    name: &CStr,
    bytes: &[u8],
    reader: Owner,
    shown: &str,
) -> Result<(), String> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let out =
        fs::openat(dst_dir, name, flags, Mode::from_raw_mode(0o600)).map_err(|e| fail(shown, e))?;
    let mut to = std::fs::File::from(out);
    to.write_all(bytes)
        .and_then(|()| to.flush())
        .map_err(|e| format!("{shown}: {e}"))?;
    own_file(&to, reader, Mode::from_raw_mode(0o400)).map_err(|e| fail(shown, e))?;
    fs::fsync(&to).map_err(|e| fail(shown, e))
}

#[cfg(test)]
#[path = "pauses_tests.rs"]
mod tests;
