//! Confined job-state reads and durable, symlink-safe atomic writes.
//!
//! Reads and directory pinning come from [`burrow_process::state_reads`].
//! Every atomic write pins the parent directory with `openat2`
//! (`RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`), creates a unique temporary file
//! with `O_EXCL | O_NOFOLLOW`, writes and `sync_all`s its contents, renames
//! it into place with `renameat`, and `sync_all`s the parent directory.

use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use rustix::fs::{self, AtFlags, Mode, OFlags, ResolveFlags};

pub use burrow_process::state_reads::{
    Dir, append, bytes, copy, directory, open, prefix, remove, remove_durable,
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

fn replace_inner(
    path: &Path,
    bytes: &[u8],
    public: bool,
    modified: Option<SystemTime>,
) -> io::Result<()> {
    let (dir, name) = open_parent(path)?;
    let tmp = stage_in(&dir, bytes, public, modified)?;
    if let Err(e) = fs::renameat(&dir, &tmp, &dir, name) {
        let _ = fs::unlinkat(&dir, &tmp, AtFlags::empty());
        return Err(e.into());
    }
    dir.sync_all()
}

/// Atomically replace a private record (mode `0600`) beneath a pinned parent
/// directory without following symlinks on either the parent or destination.
pub fn write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    replace_inner(path.as_ref(), bytes.as_ref(), false, None)
}

/// Atomically publish a deliberately public record (mode `0644`) beneath a
/// pinned parent directory without following symlinks.
pub fn write_public(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    replace_inner(path.as_ref(), bytes.as_ref(), true, None)
}

/// Atomically publish a public record with a specific modification timestamp
/// (used by queue entries whose birth time governs admission order).
pub fn write_public_at(
    path: impl AsRef<Path>,
    bytes: impl AsRef<[u8]>,
    modified: SystemTime,
) -> io::Result<()> {
    replace_inner(path.as_ref(), bytes.as_ref(), true, Some(modified))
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
