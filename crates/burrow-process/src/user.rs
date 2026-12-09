//! A program run as another user, through `runuser`, with the environment
//! it's given rather than runuser's own: the words ahead of the program
//! ([`as_user`]), which gh takes as they are, and a command from them
//! ([`prefixed`]).
use std::ffi::{OsStr, OsString};
use std::process::Command;

/// The words that run a program as `user`, ahead of it: `RUNUSER -u USER --
/// env NAME=VALUE...`, each of `env` in the order given.
pub fn as_user(runuser: impl AsRef<OsStr>, user: &str, env: &[(&str, &OsStr)]) -> Vec<OsString> {
    let mut words: Vec<OsString> = vec![
        runuser.as_ref().into(),
        "-u".into(),
        user.into(),
        "--".into(),
        "env".into(),
    ];
    words.extend(env.iter().map(|(name, value)| {
        let mut word = OsString::from(format!("{name}="));
        word.push(value);
        word
    }));
    words
}

/// `program`, with `words` ahead of it (a program and its first words, as
/// [`as_user`] gives them; none, and it's `program` alone): its own
/// arguments are still to come.
pub fn prefixed(words: &[OsString], program: impl AsRef<OsStr>) -> Command {
    match words.split_first() {
        Some((first, rest)) => {
            let mut c = Command::new(first);
            c.args(rest).arg(program);
            c
        }
        None => Command::new(program),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_as_a_user_has_runuser_and_its_environment_ahead_of_it() {
        let home = OsStr::new("/home/sam");
        let words = as_user(
            "/r/runuser",
            "sam",
            &[("HOME", home), ("X", OsStr::new("1"))],
        );
        assert_eq!(
            words,
            [
                "/r/runuser",
                "-u",
                "sam",
                "--",
                "env",
                "HOME=/home/sam",
                "X=1"
            ]
        );
        let c = prefixed(&words, "git");
        assert_eq!(c.get_program(), "/r/runuser");
        let args: Vec<&OsStr> = c.get_args().collect();
        assert_eq!(
            args,
            ["-u", "sam", "--", "env", "HOME=/home/sam", "X=1", "git"]
        );
        let alone = prefixed(&[], "git");
        assert_eq!(alone.get_program(), "git");
        assert_eq!(alone.get_args().count(), 0);
    }
}
