//! The build flags `plan`, `leg`, `shared` and `run` take alike, parsed one
//! way: the build store a build reads (`--build-store`, `--build-store-key`)
//! and a build's limits (`--max-silent-time`, `--build-timeout`,
//! `--run-timeout`), each with the same environment fallbacks and defaults.
use super::*;

/// A positive number of seconds (or attempts) a flag or variable `name` gave.
pub(crate) fn parse_u32_pos(raw: &str, name: &str) -> Result<u32> {
    let v = raw
        .trim()
        .parse::<u32>()
        .map_err(|_| err(format!("{name}: {raw:?} is not a positive integer")))?;
    if v == 0 {
        return Err(err(format!("{name} must be at least 1")));
    }
    Ok(v)
}

/// What the shared build flags gave, before any fallback: `None` for a
/// flag that wasn't given (or, for the store and its key, was given empty).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CommonBuildFlags {
    pub(crate) build_store: Option<String>,
    pub(crate) build_store_key: Option<String>,
    pub(crate) max_silent_time: Option<u32>,
    pub(crate) build_timeout: Option<u32>,
    pub(crate) run_timeout: Option<u32>,
}

/// A variable's value, trimmed, if it has one.
fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

impl CommonBuildFlags {
    /// Takes `flag` if it names the build store or its key, reading its
    /// value from `value`; false, reading nothing, for any other flag.
    pub(crate) fn take_store(
        &mut self,
        flag: &str,
        value: impl FnOnce() -> Result<String>,
    ) -> Result<bool> {
        match flag {
            "--build-store" => {
                let trimmed = value()?.trim().to_owned();
                self.build_store = (!normalize_url(&trimmed).is_empty()).then_some(trimmed);
            }
            "--build-store-key" => {
                let trimmed = value()?.trim().to_owned();
                self.build_store_key = (!trimmed.is_empty()).then_some(trimmed);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Takes `flag` if it's one of the shared build flags, reading its value
    /// from `value`; false, reading nothing, for any other flag.
    pub(crate) fn take(
        &mut self,
        flag: &str,
        value: impl FnOnce() -> Result<String>,
    ) -> Result<bool> {
        let limit = match flag {
            "--max-silent-time" => &mut self.max_silent_time,
            "--build-timeout" => &mut self.build_timeout,
            "--run-timeout" => &mut self.run_timeout,
            _ => return self.take_store(flag, value),
        };
        *limit = Some(parse_u32_pos(&value()?, flag)?);
        Ok(true)
    }

    /// The build store where no flag named one: `BUILDS_SUBSTITUTER`, then
    /// `BUILDS`; and its key, `BURROW_BUILDS_PUBLIC_KEY`, then
    /// `BUILDS_PUBLIC_KEY`.
    pub(crate) fn store_from_env(
        mut self,
        env_var: &mut impl FnMut(&str) -> Option<String>,
    ) -> Self {
        if self.build_store.is_none() {
            self.build_store = non_empty(env_var("BUILDS_SUBSTITUTER"))
                .or_else(|| non_empty(env_var("BUILDS")))
                .filter(|u| !normalize_url(u).is_empty());
        }
        if self.build_store_key.is_none() {
            self.build_store_key = non_empty(env_var("BURROW_BUILDS_PUBLIC_KEY"))
                .or_else(|| non_empty(env_var("BUILDS_PUBLIC_KEY")));
        }
        self
    }

    /// How long a build may print nothing: the flag's, or
    /// [`SILENT_SECONDS`].
    pub(crate) fn silent_seconds(&self) -> u32 {
        self.max_silent_time.unwrap_or(SILENT_SECONDS)
    }

    /// How long the whole run may take: the flag's, or [`RUN_SECONDS`].
    pub(crate) fn run_seconds(&self) -> u32 {
        self.run_timeout.unwrap_or(RUN_SECONDS)
    }

    /// How long one build may take, if limited: the flag's, or
    /// `BURROW_BUILD_TIMEOUT`'s.
    pub(crate) fn build_seconds(
        &self,
        env_var: &mut impl FnMut(&str) -> Option<String>,
    ) -> Result<Option<u32>> {
        match self.build_timeout {
            Some(v) => Ok(Some(v)),
            None => non_empty(env_var("BURROW_BUILD_TIMEOUT"))
                .map(|raw| parse_u32_pos(&raw, "BURROW_BUILD_TIMEOUT"))
                .transpose(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn parse(args: &[&str]) -> Result<(CommonBuildFlags, Vec<String>)> {
        let mut f = CommonBuildFlags::default();
        let mut rest = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let flag = args[i];
            let took = f.take(flag, || {
                i += 1;
                args.get(i)
                    .map(|v| (*v).to_owned())
                    .ok_or_else(|| err(format!("{flag} requires a value")))
            })?;
            if !took {
                rest.push(flag.to_owned());
            }
            i += 1;
        }
        Ok((f, rest))
    }

    fn env(pairs: &[(&str, &str)]) -> impl FnMut(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn takes_every_shared_flag_and_leaves_the_rest() {
        let (f, rest) = parse(&[
            "--plan",
            "--build-store",
            " https://b.example/s/ ",
            "--build-store-key",
            " k:1 ",
            "--max-silent-time",
            "60",
            "--build-timeout",
            "900",
            "--run-timeout",
            "7200",
            "--leg",
        ])
        .unwrap();
        assert_eq!(
            f,
            CommonBuildFlags {
                build_store: Some("https://b.example/s/".to_owned()),
                build_store_key: Some("k:1".to_owned()),
                max_silent_time: Some(60),
                build_timeout: Some(900),
                run_timeout: Some(7200),
            }
        );
        assert_eq!(rest, ["--plan", "--leg"]);
        assert_eq!((f.silent_seconds(), f.run_seconds()), (60, 7200));
        // An empty store (or one that's only a slash or a query) or key is none.
        let (f, _) = parse(&["--build-store", "/?priority=1", "--build-store-key", " "]).unwrap();
        assert_eq!((f.build_store, f.build_store_key), (None, None));
    }

    #[test]
    fn take_store_leaves_the_limits_alone() {
        let mut f = CommonBuildFlags::default();
        let mut read = false;
        assert!(
            !f.take_store("--max-silent-time", || {
                read = true;
                Ok("5".to_owned())
            })
            .unwrap()
        );
        assert!(!read, "a flag it doesn't take reads no value");
        assert!(
            f.take_store("--build-store", || Ok("file:///s".to_owned()))
                .unwrap()
        );
        assert_eq!(f.build_store.as_deref(), Some("file:///s"));
    }

    #[test]
    fn rejects_zero_junk_and_a_missing_value() {
        for (args, want) in [
            (
                &["--max-silent-time", "0"][..],
                "--max-silent-time must be at least 1",
            ),
            (
                &["--build-timeout", "soon"][..],
                "is not a positive integer",
            ),
            (&["--run-timeout"][..], "--run-timeout requires a value"),
        ] {
            let e = parse(args).unwrap_err().to_string();
            assert!(e.contains(want), "{args:?}: {e}");
        }
    }

    #[test]
    fn defaults_and_environment_fallbacks() {
        let f = CommonBuildFlags::default();
        assert_eq!(
            (f.silent_seconds(), f.run_seconds()),
            (SILENT_SECONDS, RUN_SECONDS)
        );
        assert_eq!(f.build_seconds(&mut env(&[])).unwrap(), None);
        assert_eq!(
            f.build_seconds(&mut env(&[("BURROW_BUILD_TIMEOUT", " 120 ")]))
                .unwrap(),
            Some(120)
        );
        assert!(
            f.build_seconds(&mut env(&[("BURROW_BUILD_TIMEOUT", "0")]))
                .is_err()
        );
        let flagged = CommonBuildFlags {
            build_timeout: Some(30),
            ..CommonBuildFlags::default()
        };
        assert_eq!(
            flagged
                .build_seconds(&mut env(&[("BURROW_BUILD_TIMEOUT", "120")]))
                .unwrap(),
            Some(30)
        );

        let from_env = CommonBuildFlags::default().store_from_env(&mut env(&[
            ("BUILDS", "https://w.example"),
            ("BUILDS_PUBLIC_KEY", "k:2"),
        ]));
        assert_eq!(from_env.build_store.as_deref(), Some("https://w.example"));
        assert_eq!(from_env.build_store_key.as_deref(), Some("k:2"));
        let preferred = CommonBuildFlags::default().store_from_env(&mut env(&[
            ("BUILDS_SUBSTITUTER", "https://r.example"),
            ("BUILDS", "https://w.example"),
            ("BURROW_BUILDS_PUBLIC_KEY", "k:1"),
            ("BUILDS_PUBLIC_KEY", "k:2"),
        ]));
        assert_eq!(preferred.build_store.as_deref(), Some("https://r.example"));
        assert_eq!(preferred.build_store_key.as_deref(), Some("k:1"));
        let flagged = CommonBuildFlags {
            build_store: Some("file:///flag".to_owned()),
            build_store_key: Some("k:flag".to_owned()),
            ..CommonBuildFlags::default()
        }
        .store_from_env(&mut env(&[
            ("BUILDS", "https://w.example"),
            ("BUILDS_PUBLIC_KEY", "k:2"),
        ]));
        assert_eq!(flagged.build_store.as_deref(), Some("file:///flag"));
        assert_eq!(flagged.build_store_key.as_deref(), Some("k:flag"));
    }
}
