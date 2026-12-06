//! The keys proj jobs are held under (`proj run --key`), and how a starter
//! makes one. Every job the machine starts is named before it starts, from
//! what the work is about and the whole start ([`of_start`]), and joins the
//! job at work under that name (`--key KEY --join`, docs/CANON.md, Jobs and
//! admission): a start retried after an error past it joins the job it
//! started instead of starting a second, one after that job has ended
//! starts the next, and one that differs in anything it passes proj (a
//! flag, a word of its task) is another key, never joined to a job told
//! otherwise.

use sha2::{Digest, Sha256};

/// The most a key may be.
pub const MAX: usize = 200;

/// What [`of_start`] adds to its subject: a slash and a [`digest`].
pub const START: usize = 17;

/// Whether proj takes `k` as a key: letters, digits and `._/:-`, at most
/// [`MAX`] of them, starting with a letter or digit.
pub fn valid(k: &str) -> bool {
    k.len() <= MAX
        && k.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/:-".contains(&b))
}

/// A repo, OWNER/NAME, as a key's part: lowercase, as GitHub matches
/// names, so one repo is one key however it's written.
pub fn repo(repo: &str) -> String {
    repo.to_ascii_lowercase()
}

/// What a key can't spell (a batch of items, a prompt) as 16 hex digits:
/// sha256 over `parts`, each ended by a NUL so no two lists of them read
/// the same. The same on every run and machine, unlike std's hasher.
pub fn digest<S: AsRef<str>>(parts: impl IntoIterator<Item = S>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_ref().as_bytes());
        hash.update([0]);
    }
    hash.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The key a start is held under: `subject`, what it's about, spelled
/// out, then a [`digest`] of `start`, every argument it passes `proj run`
/// but `--key KEY --join` (its flags, its project, its task), so a start
/// retried the same is the same key, and one that differs in anything is
/// another. proj holds every join to the same besides: it joins only a job
/// started as it is.
pub fn of_start<S: AsRef<str>>(subject: &str, start: impl IntoIterator<Item = S>) -> String {
    format!("{subject}/{}", digest(start))
}

#[cfg(test)]
mod tests {
    use super::{MAX, START, digest, of_start, repo, valid};

    #[test]
    fn keys() {
        for ok in ["upkeep/o/r/dashboard/1800000000.5", "a", "x:y-z_1"] {
            assert!(valid(ok), "{ok}");
        }
        let long = "k".repeat(MAX + 1);
        for bad in [
            "",
            ".a",
            "/a",
            "-a",
            "a b",
            "a\nb",
            "a+b",
            "ü",
            long.as_str(),
        ] {
            assert!(!valid(bad), "{bad}");
        }
    }

    #[test]
    fn a_digest_is_the_same_for_the_same_parts_and_only_those() {
        let d = digest(["sam/box#7", "sam/box#8"]);
        assert_eq!(d, digest(vec!["sam/box#7".to_owned(), "sam/box#8".into()]));
        assert_eq!(d.len(), 16);
        assert!(valid(&d), "{d}");
        assert_ne!(d, digest(["sam/box#8", "sam/box#7"]));
        // The boundary between parts is part of what's digested.
        assert_ne!(digest(["ab", "c"]), digest(["a", "bc"]));
        assert_eq!(repo("Sam/My_Box.rs"), "sam/my_box.rs");
        assert!(valid(&repo("Sam-1/a_b.c-d")));
    }

    #[test]
    fn a_starts_key_is_its_subject_and_all_it_passes() {
        let k = of_start("watchdog", ["--role", "watchdog", "box", "the task"]);
        assert_eq!(k.len(), "watchdog".len() + START);
        assert!(k.starts_with("watchdog/") && valid(&k), "{k}");
        assert_eq!(
            k,
            of_start("watchdog", ["--role", "watchdog", "box", "the task"])
        );
        assert_ne!(
            k,
            of_start(
                "watchdog",
                ["--role", "watchdog", "box", "the task, reworded"]
            )
        );
        assert_ne!(
            k,
            of_start("watchdog", ["--role", "other", "box", "the task"])
        );
        assert_ne!(
            k,
            of_start(
                "watchdog",
                ["--first", "--role", "watchdog", "box", "the task"]
            )
        );
    }
}
