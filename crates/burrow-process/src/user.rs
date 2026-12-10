//! A program run as a user through runuser, and a program run under the
//! words of another (runuser's, say) ahead of it.
use std::{
    ffi::{OsStr, OsString},
    process::Command,
};

/// runuser's words for a program run as `user`, ahead of the program: with
/// `env`'s variables set through env(1) when there are any.
pub fn as_user(runuser: impl AsRef<OsStr>, user: &str, env: &[(&str, &OsStr)]) -> Vec<OsString> {
    let mut words: Vec<OsString> = vec![
        runuser.as_ref().into(),
        "-u".into(),
        user.into(),
        "--".into(),
    ];
    if !env.is_empty() {
        words.push("env".into());
        words.extend(env.iter().map(|(key, value)| {
            let mut word = OsString::from(key);
            word.push("=");
            word.push(value);
            word
        }));
    }
    words
}

/// `program` run under `words` (the first of them the program started,
/// the rest its arguments ahead of `program`), or alone when there are
/// none; its own arguments still to come.
pub fn prefixed(words: &[OsString], program: impl AsRef<OsStr>) -> Command {
    match words.split_first() {
        Some((under, before)) => {
            let mut c = Command::new(under);
            c.args(before).arg(program);
            c
        }
        None => Command::new(program),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(c: &Command) -> Vec<&OsStr> {
        std::iter::once(c.get_program())
            .chain(c.get_args())
            .collect()
    }

    #[test]
    fn as_user_sets_env_through_env() {
        let home = OsStr::new("/home/dev");
        let path = OsStr::new("/bin:/usr/bin");
        assert_eq!(
            as_user("runuser", "dev", &[("HOME", home), ("PATH", path)]),
            [
                "runuser",
                "-u",
                "dev",
                "--",
                "env",
                "HOME=/home/dev",
                "PATH=/bin:/usr/bin"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn as_user_without_env_leaves_env_out() {
        assert_eq!(
            as_user("/run/wrappers/bin/runuser", "dev", &[]),
            ["/run/wrappers/bin/runuser", "-u", "dev", "--"].map(OsString::from)
        );
    }

    #[test]
    fn prefixed_without_words_runs_the_program() {
        let c = prefixed(&[], "gh");
        assert_eq!(words(&c), [OsStr::new("gh")]);
    }

    #[test]
    fn prefixed_runs_the_program_under_the_words() {
        let mut c = prefixed(&as_user("runuser", "dev", &[]), "gh");
        c.arg("api");
        assert_eq!(words(&c), ["runuser", "-u", "dev", "--", "gh", "api"]);
    }

    #[test]
    fn stamp_is_since_the_epoch() {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let stamp = crate::stamp();
        assert!(stamp >= before);
        assert!(stamp.as_secs() > 1_700_000_000);
    }
}
