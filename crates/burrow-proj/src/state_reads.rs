//! Confined job-state reads and durable, symlink-safe atomic writes.
//!
//! Reads and directory pinning come from [`burrow_process::state_reads`].
//! Every atomic write pins the parent directory with `openat2`
//! (`RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`), creates a unique temporary file
//! with `O_EXCL | O_NOFOLLOW`, writes and `sync_all`s its contents, renames
//! it into place with `renameat`, and `sync_all`s the parent directory.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use rustix::fs::{self, AtFlags, Mode, OFlags, RawDir, ResolveFlags};

#[cfg(test)]
pub use burrow_process::state_reads::copy;
pub use burrow_process::state_reads::{
    Dir, append, bytes, directory, open, prefix, remove, remove_durable,
};

#[cfg(test)]
mod tests;

/// Open the parent directory of `path` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`
/// and return `(parent_dir, file_name)`.
fn open_parent(path: &Path) -> io::Result<(File, &OsStr)> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(io::Error::other("state paths cannot traverse parents"));
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("state has no name"))?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("state has no parent"))?;
    let (base_path, rel) = if parent.as_os_str().is_empty() {
        (".", Path::new("."))
    } else if parent.is_absolute() {
        let stripped = parent.strip_prefix("/").unwrap_or(parent);
        (
            "/",
            if stripped.as_os_str().is_empty() {
                Path::new(".")
            } else {
                stripped
            },
        )
    } else {
        (".", parent)
    };
    let base = fs::open(
        base_path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let dir = fs::openat2(
        &base,
        rel,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?;
    Ok((File::from(dir), name))
}

/// Create a unique temp file inside the pinned `dir` with `O_EXCL | O_NOFOLLOW`,
/// write `bytes`, optionally set mode `0644` and/or mtime, and `sync_all`.
fn stage_in(
    dir: &File,
    bytes: &[u8],
    public: bool,
    modified: Option<SystemTime>,
) -> io::Result<String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let mode = if public {
        Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH
    } else {
        Mode::RUSR | Mode::WUSR
    };
    loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = format!(".state-{pid}-{seq}.tmp");
        let opened = fs::openat2(
            dir,
            &tmp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        );
        match opened {
            Ok(fd) => {
                let mut file = File::from(fd);
                let res = (|| -> io::Result<()> {
                    if public {
                        file.set_permissions(Permissions::from_mode(0o644))?;
                    }
                    file.write_all(bytes)?;
                    if let Some(at) = modified {
                        file.set_modified(at)?;
                    }
                    file.sync_all()
                })();
                if let Err(e) = res {
                    drop(file);
                    let _ = fs::unlinkat(dir, &tmp, AtFlags::empty());
                    return Err(e);
                }
                return Ok(tmp);
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

fn open_dir_for_removal(dir: &File, name: &OsStr) -> io::Result<Option<File>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
    let child = match fs::openat2(dir, name, flags, Mode::empty(), resolve) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(rustix::io::Errno::ACCESS) => {
            let pinned = match fs::openat2(
                dir,
                name,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                resolve,
            ) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            let proc_fd = format!("/proc/self/fd/{}", pinned.as_raw_fd());
            fs::chmod(&proc_fd, Mode::RUSR | Mode::WUSR | Mode::XUSR)?;
            File::from(fs::open(
                &proc_fd,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?)
        }
        Err(e) => return Err(e.into()),
    };
    let _ = fs::fchmod(&child, Mode::RUSR | Mode::WUSR | Mode::XUSR);
    Ok(Some(child))
}

fn remove_entry_in(dir: &File, name: &OsStr, depth: usize) -> io::Result<()> {
    if depth > 64 {
        return Err(io::Error::other("directory obstruction nesting too deep"));
    }
    match fs::unlinkat(dir, name, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(rustix::io::Errno::ISDIR | rustix::io::Errno::PERM) => {}
        Err(e) => return Err(e.into()),
    }
    match fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    let Some(child) = open_dir_for_removal(dir, name)? else {
        return Ok(());
    };
    let mut entries: Vec<OsString> = Vec::new();
    let mut buf = [MaybeUninit::uninit(); 4096];
    let mut raw = RawDir::new(&child, &mut buf);
    while let Some(entry) = raw.next() {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if bytes != b"." && bytes != b".." {
            entries.push(OsStr::from_bytes(bytes).to_os_string());
        }
    }
    for entry in &entries {
        remove_entry_in(&child, entry, depth + 1)?;
    }
    drop(child);
    match fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Remove a file, symlink, or obstructing directory beneath a pinned parent
/// directory without following symlinks on either the parent or destination.
pub fn remove_any(path: impl AsRef<Path>) -> io::Result<()> {
    let (dir, name) = open_parent(path.as_ref())?;
    remove_entry_in(&dir, name, 0)?;
    dir.sync_all()
}

fn replace_inner(
    path: &Path,
    bytes: &[u8],
    public: bool,
    modified: Option<SystemTime>,
    clear_dir: bool,
) -> io::Result<()> {
    let (dir, name) = open_parent(path)?;
    let tmp = stage_in(&dir, bytes, public, modified)?;
    let renamed = match fs::renameat(&dir, &tmp, &dir, name) {
        Err(rustix::io::Errno::ISDIR) if clear_dir => {
            if let Err(e) = remove_entry_in(&dir, name, 0) {
                let _ = fs::unlinkat(&dir, &tmp, AtFlags::empty());
                return Err(e);
            }
            fs::renameat(&dir, &tmp, &dir, name)
        }
        other => other,
    };
    if let Err(e) = renamed {
        let _ = fs::unlinkat(&dir, &tmp, AtFlags::empty());
        return Err(e.into());
    }
    dir.sync_all()
}

/// Atomically replace a private record (mode `0600`) beneath a pinned parent
/// directory without following symlinks on either the parent or destination.
pub fn write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    replace_inner(path.as_ref(), bytes.as_ref(), false, None, false)
}

/// Atomically publish a deliberately public record (mode `0644`) beneath a
/// pinned parent directory without following symlinks.
pub fn write_public(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    replace_inner(path.as_ref(), bytes.as_ref(), true, None, false)
}

/// Atomically publish a deliberately public record (mode `0644`), replacing any
/// obstructing directory subtree safely inside the pinned parent directory.
pub fn write_public_replacing_dir(
    path: impl AsRef<Path>,
    bytes: impl AsRef<[u8]>,
) -> io::Result<()> {
    replace_inner(path.as_ref(), bytes.as_ref(), true, None, true)
}

/// Atomically publish a public record with a specific modification timestamp
/// (used by queue entries whose birth time governs admission order).
pub fn write_public_at(
    path: impl AsRef<Path>,
    bytes: impl AsRef<[u8]>,
    modified: SystemTime,
) -> io::Result<()> {
    replace_inner(path.as_ref(), bytes.as_ref(), true, Some(modified), false)
}

/// Create `path` atomically only if it does not yet exist, returning `Ok(true)`
/// if this call created it or `Ok(false)` if another writer landed first.
pub fn create_exclusive(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<bool> {
    let (dir, name) = open_parent(path.as_ref())?;
    let tmp = stage_in(&dir, bytes.as_ref(), false, None)?;
    let linked = fs::linkat(&dir, &tmp, &dir, name, AtFlags::empty());
    let _ = fs::unlinkat(&dir, &tmp, AtFlags::empty());
    match linked {
        Ok(()) => {
            dir.sync_all()?;
            Ok(true)
        }
        Err(rustix::io::Errno::EXIST) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Atomically rename `from` to `to` within the same pinned parent directory
/// without following symlinks, and sync the parent directory.
pub fn rename_in_dir(dir_path: &Path, from: &str, to: &str) -> io::Result<()> {
    if from.contains('/') || to.contains('/') || from.is_empty() || to.is_empty() {
        return Err(io::Error::other("rename requires single filenames"));
    }
    let (dir, _) = open_parent(&dir_path.join(from))?;
    fs::renameat(&dir, from, &dir, to)?;
    dir.sync_all()
}
