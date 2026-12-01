//! The one durable whole-file write for host-owned state: a reader sees the
//! old record or the new one, never half of either, and a crash or power
//! loss after it returns keeps the new one. A unique dot-named staging file
//! in the same directory (never a fixed `.tmp` two writers could share) is
//! written and synced, renamed over the record, and the directory synced.
//!
//! These follow the path as given, symlinked state directories included.
//! A directory an untrusted writer can change goes through
//! [`crate::state_reads`], which pins it first and shares this routine.
use std::{
    fs::File,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

/// What a staging file's name starts with: a dot, so a reader listing the
/// directory can pass over one a crash left behind.
pub const STAGING_PREFIX: &str = ".state-";

/// Atomically and durably replace `path` with `bytes`, mode 0644: a record
/// other users read (a watch file, a wake file, a status).
pub fn write_public(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    write_mode(path.as_ref(), bytes.as_ref(), true)
}

/// Atomically and durably replace `path` with `bytes`, mode 0600: a record
/// only its writer reads.
pub fn write_private(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    write_mode(path.as_ref(), bytes.as_ref(), false)
}

fn write_mode(path: &Path, bytes: &[u8], public: bool) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("a record needs a file name"))?;
    let directory = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    replace_in(directory, Path::new(name), bytes, public)
}

/// Replace `name` in `directory` with `bytes`: staged under a unique name
/// there (created exclusively, mode 0600 until it's made public), synced,
/// renamed over `name`, and `directory` synced so the rename survives a
/// crash. Nothing is left behind when any step fails.
pub(crate) fn replace_in(
    directory: &Path,
    name: &Path,
    bytes: &[u8],
    public: bool,
) -> io::Result<()> {
    let mut staged = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempfile_in(directory)?;
    if public {
        staged
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    }
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    staged.persist(directory.join(name)).map_err(|e| e.error)?;
    File::open(directory)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn replaces_whole_with_the_asked_mode_and_leaves_no_staging() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("state.json");
        fs::write(&record, "old").unwrap();
        write_public(&record, b"new").unwrap();
        assert_eq!(fs::read(&record).unwrap(), b"new");
        assert_eq!(mode(&record), 0o644);
        write_private(&record, b"newer").unwrap();
        assert_eq!(fs::read(&record).unwrap(), b"newer");
        assert_eq!(mode(&record), 0o600);
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["state.json"]);
    }

    // A state directory may be a symlink (stateDir under /home): the host's
    // own writer follows it, as the plain write it replaces did.
    #[test]
    fn follows_a_symlinked_state_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("real")).unwrap();
        symlink(dir.path().join("real"), dir.path().join("state")).unwrap();
        write_public(dir.path().join("state/watch.json"), b"{}").unwrap();
        assert_eq!(fs::read(dir.path().join("real/watch.json")).unwrap(), b"{}");
    }

    // Writers never share a staging name, so concurrent writes each land
    // whole: the record is one of theirs, never a mix or a lost rename.
    #[test]
    fn concurrent_writers_never_collide() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("cleared.json");
        std::thread::scope(|s| {
            for i in 0..8u8 {
                let record = &record;
                s.spawn(move || {
                    for _ in 0..50 {
                        write_public(record, vec![b'a' + i; 4096]).unwrap();
                    }
                });
            }
        });
        let got = fs::read(&record).unwrap();
        assert_eq!(got.len(), 4096);
        assert!(got.iter().all(|&b| b == got[0]));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_missing_directory_fails_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(write_private(dir.path().join("gone/state.json"), b"x").is_err());
        assert!(write_private(Path::new("/"), b"x").is_err());
    }
}
