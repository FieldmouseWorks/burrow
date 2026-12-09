//! The ledger's access (modules/ledger.nix, `burrow.ledger.controllerUser`):
//! every top-level entry of the ledger's directory is burrow.user's, and
//! with a controller, POSIX ACLs naming that user (never its group, which
//! every producer joins) let the flow sign as burrow.user's writers do. It
//! reads the key and can't write its contents, whose owning group gets
//! nothing however the key was made; it reads and writes the files Conary's
//! writer opens in place ([`WRITABLE`]); the directory's default entries let
//! both writers append to and replace whatever the other made first. A
//! directory both writers make files in ([`WRITABLE_DIRS`]: train, segments,
//! checkpoints) is shared
//! as the ledger's directory is, and its files as [`WRITABLE`]'s are, but
//! only while its own mode lets someone besides its owner in: a directory
//! its maker kept private is never opened to anyone, whatever its name.
//! Conary makes shared directories with no mode of their own, so under the
//! directory's default entries both writers reach them, and any private
//! cache or index directory (`cache`, `index`, `etags`, `flow-etags`) 0700,
//! so no one else does. Any other directory in it (or in a
//! shared directory) is closed to everyone but its owner (no access or
//! default ACL, no permission bit for group or other), so nothing below it
//! stays reachable however deep it goes without walking deeper; its regular
//! files name no one and keep no permission bits outside what its owner can
//! reach, so cached answers and index files are their owner's alone. Each run checks
//! them all, so one a writer was still making when the last run came is
//! narrowed on the next. It says what the access is, not
//! what to add to it: no entry names anyone but the controller it has now,
//! so a controller changed or turned off keeps nothing.
//!
//! It runs as root, in a directory the controller may write, so it never
//! goes by a name twice: each entry is opened once without following a
//! link (`O_PATH | O_NOFOLLOW`), its owner set through that descriptor, and
//! its ACLs read and set through `/proc/self/fd`, which leads to that inode
//! and no other. A link the controller puts there, or swaps in between, is
//! made burrow.user's and nothing more: what it leads to is never touched.
use conary_core::layout::{self, EntryKind};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat, XattrFlags};
use rustix::io::Errno;
use rustix::process::Uid;
use std::ffi::{CStr, CString};
use std::fs::{DirBuilder, File};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The files Conary's writer opens in place (conary-core's `layout::WRITABLE_FILES`),
/// which the controller reads and writes. `REPLACED_FILES` (`key.pub`, `verified`,
/// `manifest.json`) are renamed in; `KEY_FILE` (`key`) is read only.
pub const WRITABLE: &[&str] = layout::WRITABLE_FILES;

/// The directories in the ledger both writers make files in and open them
/// in place (conary-core's `layout::WRITABLE_DIRS`: `train`, `segments`,
/// `checkpoints`). Shared as the ledger's directory is, and their regular
/// files as [`WRITABLE`]'s are, unless the directory is private to its
/// owner ([`private`]).
pub const WRITABLE_DIRS: &[&str] = layout::WRITABLE_DIRS;

const ACCESS: &str = "system.posix_acl_access";
const DEFAULT: &str = "system.posix_acl_default";

/// Whose the ledger is, and who else signs it.
#[derive(Clone, Copy, Debug)]
pub struct Access {
    /// burrow.user's uid.
    pub owner: u32,
    /// The flow's controller's, if it has one of its own.
    pub controller: Option<u32>,
}

pub mod flow;
pub mod pauses;

/// The uid `/etc/passwd`'s text `passwd` gives `name`.
pub fn uid_of(passwd: &str, name: &str) -> Option<u32> {
    ids_of(passwd, name).map(|(uid, _)| uid)
}

/// The uid and primary gid `/etc/passwd`'s text `passwd` gives `name`.
pub fn ids_of(passwd: &str, name: &str) -> Option<(u32, u32)> {
    passwd.lines().find_map(|line| {
        let mut f = line.split(':');
        if f.next() != Some(name) {
            return None;
        }
        let uid = f.nth(1)?.parse().ok()?;
        Some((uid, f.next()?.parse().ok()?))
    })
}

/// One of the directory's entries (or the directory itself, with no name),
/// held open without following a link.
#[derive(Debug)]
struct Pinned {
    name: Option<CString>,
    fd: OwnedFd,
}

impl Pinned {
    /// Its inode, as `/proc` leads to it.
    fn proc(&self) -> String {
        format!("/proc/self/fd/{}", self.fd.as_raw_fd())
    }

    fn stat(&self) -> rustix::io::Result<Stat> {
        fs::fstat(&self.fd)
    }
}

/// Visit each entry of the directory open (to read) at `fd`, pinned one at a
/// time without following a link, so open descriptors stay bounded regardless
/// of directory size. An entry gone since it was listed is skipped.
fn for_each_pinned(
    fd: &OwnedFd,
    mut f: impl FnMut(Pinned) -> rustix::io::Result<()>,
) -> rustix::io::Result<()> {
    for entry in fs::Dir::read_from(fd)? {
        let name = entry?.file_name().to_owned();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match fs::openat(fd, name.as_c_str(), flags, Mode::empty()) {
            Ok(entry) => f(Pinned {
                name: Some(name),
                fd: entry,
            })?,
            Err(Errno::NOENT) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Visit each entry of the directory `dir` pins, one at a time through
/// `dir`'s own descriptor, never by a name twice.
fn for_each_entry(
    dir: &Pinned,
    f: impl FnMut(Pinned) -> rustix::io::Result<()>,
) -> rustix::io::Result<()> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for_each_pinned(&fs::openat(&dir.fd, c".", flags, Mode::empty())?, f)
}

const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const ROOT_LOCK_DIR: &str = "/run/burrow-ledger-access";

/// Set the ledger's access in `dir`, saying what failed through `say`.
/// Whether anything did: an entry that fails doesn't stop the rest.
/// Serialized with a bounded exclusive `flock` via `burrow-process` on a
/// private lock file outside `dir` (under `/run/burrow-ledger-access` when run
/// as root) so neither `controllerUser` nor any other local user can block ACL
/// enforcement and no files are added to `dir`.
pub fn set(dir: &Path, access: &Access, say: &mut dyn FnMut(String)) -> bool {
    set_with_lock(dir, access, &default_lock_dir(), LOCK_TIMEOUT, say)
}

fn set_with_lock(
    dir: &Path,
    access: &Access,
    lock_dir: &Path,
    timeout: Duration,
    say: &mut dyn FnMut(String),
) -> bool {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match fs::open(dir, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return false,
        Err(e) => {
            say(format!("{}: {e}", dir.display()));
            return true;
        }
    };
    let dir_stat = match fs::fstat(&fd) {
        Ok(st) => st,
        Err(e) => {
            say(format!("{}: {e}", dir.display()));
            return true;
        }
    };
    let _lock = match acquire_lock(lock_dir, &dir_stat, timeout) {
        Ok(lock) => lock,
        Err(e) => {
            say(format!("{}: {e}", dir.display()));
            return true;
        }
    };
    let root = Pinned { name: None, fd };
    let mut failed = settle(access, &root, In::Ledger, ".", say);
    if let Err(e) = for_each_pinned(&root.fd, |entry| {
        let name = entry
            .name
            .as_deref()
            .map_or(".".into(), CStr::to_string_lossy);
        failed |= settle(access, &entry, In::Ledger, &name, say);
        Ok(())
    }) {
        say(format!("{}: {e}", dir.display()));
        failed = true;
    }
    failed
}

fn default_lock_dir() -> PathBuf {
    let euid = rustix::process::geteuid().as_raw();
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    lock_dir_for(euid, xdg.as_deref(), &std::env::temp_dir())
}

fn lock_dir_for(euid: u32, xdg_runtime_dir: Option<&Path>, temp_dir: &Path) -> PathBuf {
    if euid == 0 {
        return PathBuf::from(ROOT_LOCK_DIR);
    }
    if let Some(runtime) = xdg_runtime_dir
        && !runtime.as_os_str().is_empty()
        && std::fs::symlink_metadata(runtime).is_ok_and(|meta| {
            meta.is_dir() && meta.uid() == euid && meta.permissions().mode() & 0o077 == 0
        })
    {
        return runtime.join("burrow-ledger-access");
    }
    temp_dir.join(format!("burrow-ledger-access-{euid}"))
}

fn lock_file_name(dir_stat: &Stat) -> String {
    format!("{:x}-{:x}.lock", dir_stat.st_dev, dir_stat.st_ino)
}

/// Acquire a bounded exclusive `flock` (via `burrow_process::lock`) on a
/// caller-private `0600` lock file inside a `0700` directory outside `dir`.
fn acquire_lock(lock_dir: &Path, dir_stat: &Stat, timeout: Duration) -> io::Result<File> {
    let euid = rustix::process::geteuid().as_raw();
    match DirBuilder::new().mode(0o700).create(lock_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir_fd = fs::open(lock_dir, dir_flags, Mode::empty()).map_err(io::Error::from)?;
    let lock_dir_stat = fs::fstat(&dir_fd).map_err(io::Error::from)?;
    if lock_dir_stat.st_uid != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{}: lock directory owned by uid {}, expected {euid}",
                lock_dir.display(),
                lock_dir_stat.st_uid
            ),
        ));
    }
    if lock_dir_stat.st_mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{}: lock directory mode {:04o} is accessible to other users",
                lock_dir.display(),
                lock_dir_stat.st_mode & 0o7777
            ),
        ));
    }

    let name = lock_file_name(dir_stat);
    let lock_name = CString::new(name.as_str()).expect("hex dev-ino lock name has no NUL");
    let file_flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let lock_fd = fs::openat(
        &dir_fd,
        lock_name.as_c_str(),
        file_flags,
        Mode::from_raw_mode(0o600),
    )
    .map_err(io::Error::from)?;
    let lock_stat = fs::fstat(&lock_fd).map_err(io::Error::from)?;
    if FileType::from_raw_mode(lock_stat.st_mode) != FileType::RegularFile
        || lock_stat.st_uid != euid
        || lock_stat.st_mode & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{}/{name}: lock file must be a private 0600 regular file owned by uid {euid}",
                lock_dir.display()
            ),
        ));
    }
    let file = File::from(lock_fd);
    burrow_process::lock::lock_exclusive(&file, timeout)?;
    Ok(file)
}

/// Where an entry is: in the ledger's directory (or that directory itself),
/// or in a shared directory in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum In {
    Ledger,
    Shared,
}

/// [`one`] on `p`, called `name` in what it says: whether it, or anything
/// in it, failed. An entry that fails doesn't stop the rest.
fn settle(access: &Access, p: &Pinned, at: In, name: &str, say: &mut dyn FnMut(String)) -> bool {
    match one(access, p, at, name, say) {
        Ok(failed) => failed,
        Err(e) => {
            say(format!("{name}: {e}"));
            true
        }
    }
}

/// Whether a directory with `mode` is its owner's alone: no permission bit
/// for its group or anyone else, which with an ACL are its mask, and so
/// every named entry's reach.
fn private(mode: u32) -> bool {
    mode & 0o077 == 0
}

fn one(
    access: &Access,
    p: &Pinned,
    at: In,
    name: &str,
    say: &mut dyn FnMut(String),
) -> rustix::io::Result<bool> {
    if p.stat()?.st_uid != access.owner {
        // The descriptor's own inode: a link stays a link, burrow.user's.
        let owner = Some(Uid::from_raw(access.owner));
        fs::chownat(&p.fd, c"", owner, None, AtFlags::EMPTY_PATH)?;
    }
    // Read again: a chown clears set-id bits.
    let st = p.stat()?;
    let kind = FileType::from_raw_mode(st.st_mode);
    if !matches!(kind, FileType::RegularFile | FileType::Directory) {
        return Ok(false);
    }
    let dir = kind == FileType::Directory;
    let path = p.proc();
    let now = read(&path, ACCESS)?;
    let default_now = if dir { read(&path, DEFAULT)? } else { None };
    let what = match (at, p.name.as_deref(), dir) {
        (In::Shared, _, true) => What::Dir,
        (In::Shared, _, false) => What::SharedFile,
        (In::Ledger, None, _) => What::Ledger,
        (In::Ledger, Some(n), true) => match n.to_str().ok().and_then(layout::classify) {
            Some(EntryKind::WritableDir) => {
                // Its own mode, read after the chown on the inode pinned, so
                // nothing renamed in or out since changes what decides it.
                if !private(st.st_mode) {
                    What::SharedDir
                } else {
                    if access.controller.is_some() {
                        say(format!(
                            "{name}: private to its owner, so the controller can't share it"
                        ));
                    }
                    What::Dir
                }
            }
            Some(
                EntryKind::PrivateDir
                | EntryKind::SecretKey
                | EntryKind::WritableFile
                | EntryKind::ReplacedFile,
            )
            | None => What::Dir,
        },
        (In::Ledger, Some(n), false) => What::File(n.to_bytes()),
    };
    let want = want(access, what, st.st_mode, now.as_ref(), default_now.as_ref());
    match &want.access {
        Some(want) if now.as_ref() != Some(want) => {
            fs::setxattr(&path, ACCESS, &want.encode(), XattrFlags::empty())?;
        }
        None if now.is_some() || want.limit != 0o777 => unacl(p, now.as_ref(), want.limit)?,
        _ => {}
    }
    match (&want.default, &default_now) {
        (Some(want), now) if now.as_ref() != Some(want) => {
            fs::setxattr(&path, DEFAULT, &want.encode(), XattrFlags::empty())?;
        }
        (None, Some(_)) => remove_xattr(&path, DEFAULT)?,
        _ => {}
    }
    match what {
        // A directory in the ledger (`cache`, `index`, legacy `etags`) that took its default entries
        // when it was made gave them to what was made in it, and a writer
        // may still be making more: what it holds is checked on every run,
        // against the directory as it is now its own entries are gone.
        What::Dir => strip_entries(p, reach(p.stat()?.st_mode))?,
        // What it holds, each as an entry of the ledger's is.
        What::SharedDir => {
            let mut failed = false;
            for_each_entry(p, |e| {
                let each = format!(
                    "{name}/{}",
                    e.name.as_deref().map_or("".into(), CStr::to_string_lossy)
                );
                failed |= settle(access, &e, In::Shared, &each, say);
                Ok(())
            })?;
            return Ok(failed);
        }
        _ => {}
    }
    Ok(false)
}

/// Take the access ACL `read` (if any) off the inode `p` pins, and leave
/// its mode no wider than [`stripped`] and the permission bits `limit`.
/// The mode is read once the ACL is off, never before: a writer's chmod
/// since `read` rewrote the ACL's mask, and so the mode's group bits, and
/// a mode from before it would set back what that chmod took away. A chmod
/// between that read and this one's is still overwritten; what this sets
/// is never wider than the mode it read.
fn unacl(p: &Pinned, read: Option<&Acl>, limit: u32) -> rustix::io::Result<()> {
    let path = p.proc();
    if read.is_some() {
        remove_xattr(&path, ACCESS)?;
    }
    let mode = p.stat()?.st_mode;
    let narrowed = read.map_or(mode & 0o7777, |acl| stripped(mode, acl)) & (0o7000 | limit);
    if narrowed != mode & 0o7777 {
        fs::chmod(&path, Mode::from_raw_mode(narrowed))?;
    }
    Ok(())
}

/// Remove xattr `name` from `path`, tolerating `ENODATA` and `ENOENT` in case
/// the attribute or entry was already cleared since it was read.
fn remove_xattr(path: &str, name: &str) -> rustix::io::Result<()> {
    ignore_missing_xattr(fs::removexattr(path, name))
}

fn ignore_missing_xattr(res: rustix::io::Result<()>) -> rustix::io::Result<()> {
    match res {
        Ok(()) | Err(Errno::NODATA | Errno::NOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

/// The permission bits a file in a directory with `mode` may have: none
/// for a class that can't search the directory, and so never reaches it.
fn reach(mode: u32) -> u32 {
    [6, 3, 0]
        .into_iter()
        .filter(|shift| (mode >> shift) & 1 == 1)
        .map(|shift| 7 << shift)
        .sum()
}

/// The mode an inode keeps once its ACL `acl` is gone, `mode` being its
/// mode with the ACL off (whose group bits are what the mask was): each
/// class with what it had in effect, and no more. The owning group's bits
/// are its entry's as far as the mask lets them through, so a directory
/// Conary made 0700 under the ledger's default entries (owning group
/// `r-x`, mask `---`) stays 0700, where `setfacl -b` would make it 0750.
/// It only clears bits `mode` has, so a chmod `acl` predates stays.
fn stripped(mode: u32, acl: &Acl) -> u32 {
    let group = acl.perm(GROUP_OBJ).map_or(7, u32::from);
    mode & (0o7707 | group << 3)
}

/// No ACL on any regular file in the directory `dir`, each pinned as the
/// ledger's entries are, and no permission bit outside `limit`.
fn strip_entries(dir: &Pinned, limit: u32) -> rustix::io::Result<()> {
    for_each_entry(dir, |file| {
        if FileType::from_raw_mode(file.stat()?.st_mode) != FileType::RegularFile {
            return Ok(());
        }
        unacl(&file, read(&file.proc(), ACCESS)?.as_ref(), limit)
    })
}

/// Which of the ledger's entries an inode is.
#[derive(Clone, Copy, Debug)]
enum What<'a> {
    /// The ledger's directory itself.
    Ledger,
    /// A directory both writers make files in ([`WRITABLE_DIRS`]), and
    /// that lets them.
    SharedDir,
    /// Any other directory in it (`cache`, `index`, legacy `etags`), or in one of those.
    Dir,
    /// A file in it, by its name.
    File(&'a [u8]),
    /// A regular file in a directory both writers make files in.
    SharedFile,
}

/// The ACLs an entry should have (`None`: none at all), and the mode
/// permission bits it may keep when its access ACL is `None`.
#[derive(Debug, PartialEq, Eq)]
struct Want {
    access: Option<Acl>,
    default: Option<Acl>,
    limit: u32,
}

/// What `what`, with `mode` and the access and default ACLs it has now,
/// should have.
fn want(
    access: &Access,
    what: What,
    mode: u32,
    now: Option<&Acl>,
    default_now: Option<&Acl>,
) -> Want {
    let limit = match what {
        What::Dir => 0o700,
        _ => 0o777,
    };
    let none = Want {
        access: None,
        default: None,
        limit,
    };
    let Some(cuid) = access.controller else {
        return none;
    };
    let base = Base::of(mode, now);
    let only = |acl| Want {
        access: Some(acl),
        default: None,
        limit,
    };
    match what {
        // The controller writes it, and what either writer makes in it
        // takes both.
        What::Ledger | What::SharedDir => {
            let rwx = 7;
            let dbase = default_now.map_or(base, |d| Base::of(0, Some(d)));
            Want {
                access: Some(base.with(&[(cuid, rwx)], base.group | rwx)),
                default: Some(dbase.with(&[(cuid, rwx), (access.owner, rwx)], dbase.group | rwx)),
                limit,
            }
        }
        What::Dir => none,
        What::SharedFile => only(base.with(&[(cuid, 6)], base.group | 6)),
        What::File(name) => match std::str::from_utf8(name).ok().and_then(layout::classify) {
            // Set whole: the owner reads and writes it, the controller reads
            // it, and no one else, its owning group included.
            Some(EntryKind::SecretKey) => {
                let key = Base {
                    user: 6,
                    group: 0,
                    other: 0,
                };
                only(key.with(&[(cuid, 4)], 4))
            }
            Some(EntryKind::WritableFile) => only(base.with(&[(cuid, 6)], base.group | 6)),
            // Replaced files (`key.pub`, `verified`, `manifest.json`) and
            // anything else keep the controller's entry its default gave it,
            // and no one else's, through the mask it has.
            Some(EntryKind::ReplacedFile | EntryKind::WritableDir | EntryKind::PrivateDir)
            | None => {
                let Some(now) = now else { return none };
                let named = |e: &Entry| matches!(e.tag, USER | GROUP);
                let kept: Vec<Entry> = now
                    .0
                    .iter()
                    .copied()
                    .filter(|e| !named(e) || e.tag == USER && e.id == cuid)
                    .collect();
                if kept.iter().any(named) {
                    only(Acl(kept))
                } else {
                    none
                }
            }
        },
    }
}

/// The ACL `name` of the inode at `path`, if it has one.
fn read(path: &str, name: &str) -> rustix::io::Result<Option<Acl>> {
    let mut buf = vec![0u8; 65536];
    match fs::getxattr(path, name, &mut buf[..]) {
        Ok(n) => Acl::decode(&buf[..n]).map(Some).ok_or(Errno::INVAL),
        // A file system without ACLs has none to take away: setting one
        // there still fails.
        Err(Errno::NODATA | Errno::NOTSUP) => Ok(None),
        Err(e) => Err(e),
    }
}

const USER_OBJ: u16 = 0x01;
const USER: u16 = 0x02;
const GROUP_OBJ: u16 = 0x04;
const GROUP: u16 = 0x08;
const MASK: u16 = 0x10;
const OTHER: u16 = 0x20;
const NO_ID: u32 = u32::MAX;

/// One entry, as the kernel keeps it: sorted by tag, then id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    tag: u16,
    id: u32,
    perm: u16,
}

/// An ACL in the kernel's form (its xattr, version 2).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Acl(Vec<Entry>);

impl Acl {
    fn decode(bytes: &[u8]) -> Option<Self> {
        let (version, rest) = bytes.split_first_chunk::<4>()?;
        if u32::from_le_bytes(*version) != 2 || rest.len() % 8 != 0 {
            return None;
        }
        let (chunks, _) = rest.as_chunks::<8>();
        let mut entries: Vec<Entry> = chunks
            .iter()
            .map(|e| Entry {
                tag: u16::from_le_bytes([e[0], e[1]]),
                perm: u16::from_le_bytes([e[2], e[3]]),
                id: u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            })
            .collect();
        entries.sort();
        Some(Acl(entries))
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = 2u32.to_le_bytes().to_vec();
        for e in &self.0 {
            out.extend(e.tag.to_le_bytes());
            out.extend(e.perm.to_le_bytes());
            out.extend(e.id.to_le_bytes());
        }
        out
    }

    fn perm(&self, tag: u16) -> Option<u16> {
        self.0.iter().find(|e| e.tag == tag).map(|e| e.perm)
    }
}

/// An inode's owner, owning group and other permissions: its ACL's, or
/// its mode's where it has none (with an ACL, the mode's group bits are the
/// mask).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Base {
    user: u16,
    group: u16,
    other: u16,
}

impl Base {
    fn of(mode: u32, acl: Option<&Acl>) -> Self {
        let bits = |shift: u32| ((mode >> shift) & 7) as u16;
        let from = |tag, shift| acl.and_then(|a| a.perm(tag)).unwrap_or(bits(shift));
        Base {
            user: from(USER_OBJ, 6),
            group: from(GROUP_OBJ, 3),
            other: from(OTHER, 0),
        }
    }

    /// This base, with `named` users each given their perms, through `mask`.
    fn with(&self, named: &[(u32, u16)], mask: u16) -> Acl {
        let mut entries = vec![
            Entry {
                tag: USER_OBJ,
                id: NO_ID,
                perm: self.user,
            },
            Entry {
                tag: GROUP_OBJ,
                id: NO_ID,
                perm: self.group,
            },
            Entry {
                tag: MASK,
                id: NO_ID,
                perm: mask & 7,
            },
            Entry {
                tag: OTHER,
                id: NO_ID,
                perm: self.other,
            },
        ];
        entries.extend(named.iter().map(|&(id, perm)| Entry {
            tag: USER,
            id,
            perm,
        }));
        entries.sort();
        entries.dedup_by_key(|e| (e.tag, e.id));
        Acl(entries)
    }
}

#[cfg(test)]
mod tests;
