//! Who holds a busy slot, for `heavy status`: its pid, how long it has run
//! and what it runs, read from /proc, best effort. The slot's lock alone says
//! whether it's busy; this only adds who has it, and adds nothing where
//! /proc can't say: no /proc/locks, a holder in another PID namespace (it
//! shows there as pid 0), or one whose /proc entry can't be read (gone,
//! or hidden by hidepid). It reads and never writes.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::{fstat, major, minor};
use rustix::param::clock_ticks_per_second;

use crate::{Call, Class, parse};

/// The most characters of a holder's command a status line shows.
const WIDTH: usize = 80;

/// How many times /proc/locks is read for a busy slot's line. The kernel
/// hands it out a page at a time, each from a position in the list, so a
/// lock let go between two reads can shift the slot's line past both: a
/// read without it is tried again.
const READS: usize = 3;

/// A /proc to read holders from: the system's, or a test's stand-in.
pub(crate) struct Proc {
    root: PathBuf,
}

impl Proc {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Proc {
        Proc { root: root.into() }
    }

    /// Who holds the lock on `slot`, as a status line says it (`pid 1234,
    /// 12m34s, cargo test ...`), or none if /proc can't say. The time is the
    /// holder's own since it started, so for heavy its wait in line too.
    pub(crate) fn holder(&self, slot: &File) -> Option<String> {
        let stat = fstat(slot).ok()?;
        let (major, minor) = (major(stat.st_dev), minor(stat.st_dev));
        let pid = (0..READS).find_map(|_| {
            let locks = fs::read_to_string(self.root.join("locks")).ok()?;
            lock_holder(&locks, major, minor, stat.st_ino)
        })?;
        let dir = self.root.join(pid.to_string());
        let uptime = fs::read_to_string(self.root.join("uptime")).ok()?;
        let started = fs::read_to_string(dir.join("stat")).ok()?;
        let secs = running_for(&started, &uptime, clock_ticks_per_second())?;
        let command = shown(&fs::read(dir.join("cmdline")).ok()?)?;
        Some(format!("pid {pid}, {}, {command}", duration(secs)))
    }
}

/// The pid that holds an exclusive flock(2) on the file `major:minor:ino`
/// names, from /proc/locks' `N: FLOCK ADVISORY WRITE PID MAJ:MIN:INO 0 EOF`
/// lines, the device numbers in hex and the inode in decimal. A waiter's
/// line (`N: -> FLOCK ...`) holds nothing, line.rs's places are OFDLCK
/// read locks, and pid 0 is a holder /proc can't name here.
pub(crate) fn lock_holder(locks: &str, major: u32, minor: u32, ino: u64) -> Option<u32> {
    let file = format!("{major:02x}:{minor:02x}:{ino}");
    locks.lines().find_map(|line| {
        let words: Vec<&str> = line.split_whitespace().skip(1).take(5).collect();
        match words[..] {
            ["FLOCK", _, "WRITE", pid, f] if f == file => pid.parse().ok().filter(|&p| p > 0),
            _ => None,
        }
    })
}

/// Seconds a process has run, from its /proc/PID/stat (its starttime, the
/// 22nd field, in clock ticks since boot) and /proc/uptime.
pub(crate) fn running_for(stat: &str, uptime: &str, ticks: u64) -> Option<u64> {
    // Its name, the 2nd field, may hold spaces and parentheses: the fields
    // after it start past the last `)`, at the 3rd.
    let after = &stat[stat.rfind(')')? + 1..];
    let started: u64 = after.split_whitespace().nth(22 - 3)?.parse().ok()?;
    let up: u64 = uptime.split(['.', ' ']).next()?.parse().ok()?;
    Some(up.saturating_sub(started.checked_div(ticks)?))
}

/// `secs` as `45s`, `12m34s` or `1h02m03s`.
pub(crate) fn duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m{s:02}s")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

/// A holder's command line (/proc/PID/cmdline, its words each ended by a
/// NUL) as a status line shows it: for heavy, the command it runs; one line
/// of at most [`WIDTH`] characters. None if there's nothing to show.
pub(crate) fn shown(cmdline: &[u8]) -> Option<String> {
    let cmdline = cmdline.strip_suffix(&[0]).unwrap_or(cmdline);
    let words: Vec<OsString> = cmdline
        .split(|&b| b == 0)
        .map(|w| OsStr::from_bytes(w).to_owned())
        .collect();
    let words = heavys_command(&words).unwrap_or(words);
    let text: Vec<String> = words
        .iter()
        .map(|w| w.to_string_lossy().into_owned())
        .collect();
    let line = one_line(&text.join(" "), WIDTH);
    (!line.is_empty()).then_some(line)
}

/// The command a `heavy CONFIG [OPTIONS] [--] COMMAND...` line runs (or
/// burrow-heavy's), its options read as heavy reads them; none for any
/// other line.
fn heavys_command(words: &[OsString]) -> Option<Vec<OsString>> {
    let (program, rest) = words.split_first()?;
    let name = Path::new(program).file_name()?;
    if name != "heavy" && name != "burrow-heavy" {
        return None;
    }
    match parse(rest.get(1..)?, Class::Ordinary)? {
        Call::Run(run) => Some(run.command),
        Call::Status => None,
    }
}

/// `text` on one line: each control or space character (a newline, a tab,
/// an escape) a space, each run of them one, and past `width` characters
/// cut, with `...` to say so.
pub(crate) fn one_line(text: &str, width: usize) -> String {
    let mut line = String::new();
    for c in text.chars() {
        if !(c.is_control() || c.is_whitespace()) {
            line.push(c);
        } else if !line.is_empty() && !line.ends_with(' ') {
            line.push(' ');
        }
    }
    let line = line.trim_end();
    if line.chars().count() <= width {
        return line.to_owned();
    }
    let cut: String = line.chars().take(width.saturating_sub(3)).collect();
    format!("{}...", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stat line for a process named `name` started `start` ticks after boot.
    fn stat(name: &str, start: u64) -> String {
        let mut fields = vec!["S".to_owned()];
        fields.extend((4..22).map(|i| i.to_string()));
        fields.push(start.to_string());
        fields.extend(["4242424".to_owned(), "99".to_owned()]);
        format!("4242 ({name}) {}\n", fields.join(" "))
    }

    #[test]
    fn the_holder_is_the_flock_write_line_on_the_slots_file() {
        let locks = "\
1: POSIX  ADVISORY  WRITE 900 00:19:5604 0 EOF
2: OFDLCK ADVISORY  READ -1 00:19:5603 4611686018427387904 4611686018427387904
3: FLOCK  ADVISORY  READ 901 00:19:5604 0 EOF
4: FLOCK  ADVISORY  WRITE 902 00:19:56040 0 EOF
5: FLOCK  ADVISORY  WRITE 903 103:1e:5604 0 EOF
6: FLOCK  ADVISORY  WRITE 1200952 00:19:5604 0 EOF
6: -> FLOCK  ADVISORY  WRITE 904 00:19:5604 0 EOF
";
        assert_eq!(lock_holder(locks, 0, 0x19, 5604), Some(1_200_952));
        // Device numbers in hex, two digits at least.
        assert_eq!(lock_holder(locks, 0x103, 0x1e, 5604), Some(903));
        assert_eq!(
            lock_holder(locks, 0, 0x19, 5603),
            None,
            "a place in line holds no slot"
        );
        assert_eq!(lock_holder(locks, 0, 0x19, 5605), None);
        assert_eq!(lock_holder("", 0, 0x19, 5604), None);
        // Only a waiter, or a holder in another PID namespace: no one to name.
        let unnamed = "\
6: FLOCK  ADVISORY  WRITE 0 00:19:5604 0 EOF
6: -> FLOCK  ADVISORY  WRITE 904 00:19:5604 0 EOF
";
        assert_eq!(lock_holder(unnamed, 0, 0x19, 5604), None);
    }

    #[test]
    fn how_long_a_holder_has_run_is_from_its_start_and_the_uptime() {
        let started = stat("sh", 100 * 1000);
        assert_eq!(running_for(&started, "1754.32 9000.10\n", 100), Some(754));
        // A name with spaces and parentheses doesn't shift the fields.
        let odd = stat("a) (b c) 7 8", 100 * 1000);
        assert_eq!(running_for(&odd, "1754.32 9000.10\n", 100), Some(754));
        // Nothing it can read: none, not a guess.
        assert_eq!(running_for("4242 (sh) S 1 2", "1754.32 1\n", 100), None);
        assert_eq!(running_for(&started, "", 100), None);
        assert_eq!(running_for(&started, "1754.32 1\n", 0), None);
        assert_eq!(running_for("", "1754.32 1\n", 100), None);
        for (secs, said) in [
            (0, "0s"),
            (45, "45s"),
            (754, "12m34s"),
            (3600, "1h00m00s"),
            (4 * 3600 + 3 * 60 + 2, "4h03m02s"),
        ] {
            assert_eq!(duration(secs), said);
        }
    }

    #[test]
    fn a_heavy_holders_command_is_what_it_runs() {
        for (cmdline, said) in [
            (
                &b"heavy\0/nix/store/x-heavy.json\0--\0cargo\0test\0--locked\0"[..],
                "cargo test --locked",
            ),
            (
                b"/nix/store/y-heavy/bin/heavy\0/nix/store/x-heavy.json\0--nix-jobs\x003\0--timeout\x00600\0--\0nix\0build\0",
                "nix build",
            ),
            (b"burrow-heavy\0c.json\0--gate\0make\0-j\0", "make -j"),
            // `--` after it is the command's own.
            (b"heavy\0c.json\0--\0sh\0-c\0a -- b\0", "sh -c a -- b"),
            // Not heavy: the whole line.
            (b"flock\0/run/burrow-heavy/slot1\0sleep\x00600\0", "flock /run/burrow-heavy/slot1 sleep 600"),
            (b"/x/heavy-0123abcd\0slot2\0", "/x/heavy-0123abcd slot2"),
            // One heavy can't read is shown as it is.
            (b"heavy\0c.json\0--wait\0", "heavy c.json --wait"),
            // A command line rewritten without NULs.
            (b"postgres: writer process", "postgres: writer process"),
        ] {
            assert_eq!(shown(cmdline).as_deref(), Some(said), "{cmdline:?}");
        }
        assert_eq!(shown(b""), None);
        assert_eq!(shown(b"\0"), None);
    }

    #[test]
    fn a_command_is_shown_on_one_clean_line_of_its_width() {
        let script =
            b"heavy\0c.json\0--\0sh\0-ec\0\n  echo \"=== tests ===\"\n\tcargo test\x1b[2J\r\n\0";
        assert_eq!(
            shown(script).as_deref(),
            Some("sh -ec echo \"=== tests ===\" cargo test [2J")
        );
        assert_eq!(one_line("a\u{7f}b\u{85}c\u{2028}d", 80), "a b c d");
        let long = "x".repeat(100);
        let cut = one_line(&long, 80);
        assert_eq!(cut, format!("{}...", "x".repeat(77)));
        assert_eq!(cut.chars().count(), 80);
        // Cut by characters, never inside one.
        let wide = "é".repeat(100);
        assert_eq!(one_line(&wide, 10), format!("{}...", "é".repeat(7)));
        // Not cut mid-word with spaces left before the mark.
        assert_eq!(one_line("abcdef ghij", 10), "abcdef...");
        assert_eq!(one_line(&"y".repeat(80), 80), "y".repeat(80));
        let invalid = shown(b"cat\0\xff\xfe\0").unwrap();
        assert_eq!(invalid, "cat \u{fffd}\u{fffd}");
    }

    /// A stand-in /proc with what `files` name (path, contents), and a slot
    /// held by pid 4242 if `held`, in /proc/locks.
    fn proc_with(slot: &File, files: &[(&str, &[u8])], held: Option<u32>) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let stat = fstat(slot).unwrap();
        for (path, contents) in files {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        if let Some(pid) = held {
            let line = format!(
                "1: FLOCK  ADVISORY  WRITE {pid} {:02x}:{:02x}:{} 0 EOF\n",
                major(stat.st_dev),
                minor(stat.st_dev),
                stat.st_ino
            );
            fs::write(root.path().join("locks"), line).unwrap();
        }
        root
    }

    #[test]
    fn a_holder_is_named_only_when_proc_says_who_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let slot = File::create(dir.path().join("slot1")).unwrap();
        let ticks = clock_ticks_per_second();
        let started = stat("heavy", 1000 * ticks);
        let all: [(&str, &[u8]); 3] = [
            ("uptime", b"1754.32 9000.10\n"),
            ("4242/stat", started.as_bytes()),
            ("4242/cmdline", b"heavy\0c.json\0--\0cargo\0test\0"),
        ];
        let proc = proc_with(&slot, &all, Some(4242));
        assert_eq!(
            Proc::new(proc.path()).holder(&slot).as_deref(),
            Some("pid 4242, 12m34s, cargo test")
        );
        // Each thing missing leaves the line just `busy`.
        assert_eq!(
            Proc::new(proc_with(&slot, &all, None).path()).holder(&slot),
            None
        );
        assert_eq!(
            Proc::new(proc_with(&slot, &all, Some(0)).path()).holder(&slot),
            None
        );
        assert_eq!(
            Proc::new(proc_with(&slot, &all, Some(77)).path()).holder(&slot),
            None
        );
        for gone in 0..all.len() {
            let mut some = all.to_vec();
            some.remove(gone);
            let proc = proc_with(&slot, &some, Some(4242));
            assert_eq!(
                Proc::new(proc.path()).holder(&slot),
                None,
                "without {}",
                all[gone].0
            );
        }
        let garbled = [all[0], ("4242/stat", &b"4242 (heavy) S 1"[..]), all[2]];
        let proc = proc_with(&slot, &garbled, Some(4242));
        assert_eq!(
            Proc::new(proc.path()).holder(&slot),
            None,
            "a stat it can't read"
        );
        let empty = [all[0], all[1], ("4242/cmdline", &b""[..])];
        let proc = proc_with(&slot, &empty, Some(4242));
        assert_eq!(
            Proc::new(proc.path()).holder(&slot),
            None,
            "no command line"
        );
        assert_eq!(Proc::new(dir.path().join("no-proc")).holder(&slot), None);
    }
}
