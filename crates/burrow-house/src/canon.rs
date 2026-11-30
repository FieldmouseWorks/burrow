//! I8, one owner per rule (docs/CANON.md): every crate in a repo's `crates/`
//! is accounted for in its canon's crate map, §1, so a new crate can't
//! arrive without saying which subsystem owns it and what it may never
//! duplicate. The repo's own test holds its tree to this
//! (tests/canon.rs); here is what counts as named.
//!
//! A crate is named when §1 (from its `## 1.` heading to the next `## `
//! heading) has its exact name in backticks. A name elsewhere in the canon,
//! or one that only contains it (`burrow-settings-door` for
//! `burrow-settings`), doesn't count.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

/// The canon, from the repo's root.
pub const CANON: &str = "docs/CANON.md";

/// How the crate map's section heading starts.
pub const MAP: &str = "## 1.";

/// The names §1 of `canon` gives in backticks, or why it has no §1.
pub fn named(canon: &str) -> Result<BTreeSet<String>, String> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"`([A-Za-z0-9][A-Za-z0-9_-]*)`").expect("the name pattern compiles")
    });
    let mut lines = canon.lines().skip_while(|l| !l.starts_with(MAP));
    if lines.next().is_none() {
        return Err(format!(
            "{CANON} has no crate map: no heading starting '{MAP}'"
        ));
    }
    let mut names = BTreeSet::new();
    for line in lines.take_while(|l| !l.starts_with("## ")) {
        names.extend(NAME.captures_iter(line).map(|c| c[1].to_owned()));
    }
    Ok(names)
}

/// The crates under `dir`: each directory with a Cargo.toml of its own,
/// sorted. Build output (`target/`) has none.
pub fn crates(dir: &Path) -> Result<Vec<String>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        if entry.path().join("Cargo.toml").is_file() {
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| format!("{}: a crate's name isn't UTF-8", entry.path().display()))?;
            found.push(name.to_owned());
        }
    }
    found.sort();
    Ok(found)
}

/// The crates `canon`'s §1 doesn't name. It fails closed: a canon with no
/// §1, or no crates at all (a path gone wrong), is an error, never a pass.
pub fn unregistered(canon: &str, crates: &[String]) -> Result<Vec<String>, String> {
    if crates.is_empty() {
        return Err("no crates to hold to the canon: is the path right?".into());
    }
    let named = named(canon)?;
    Ok(crates
        .iter()
        .filter(|c| !named.contains(c.as_str()))
        .cloned()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{crates, named, unregistered};

    const CANON: &str = "# Canon\n\nIntro names `burrow-intro`.\n\n## 1. System map\n\n| Target | Absorbs |\n|---|---|\n| `burrow-settings` | `burrow-grants`, `burrow-door` |\n\nDeleted: `burrow-old`.\n\n## 2. Invariants\n\nNames `burrow-later` too.\n";

    fn list(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn a_crate_in_the_map_is_named() {
        assert_eq!(
            unregistered(
                CANON,
                &list(&["burrow-settings", "burrow-grants", "burrow-old"])
            ),
            Ok(vec![])
        );
    }

    #[test]
    fn a_crate_missing_from_the_map_is_found() {
        assert_eq!(
            unregistered(CANON, &list(&["burrow-settings", "burrow-new"])),
            Ok(list(&["burrow-new"]))
        );
    }

    #[test]
    fn only_section_one_counts() {
        // Named before §1 or after it: still unregistered.
        assert_eq!(
            unregistered(CANON, &list(&["burrow-intro", "burrow-later"])),
            Ok(list(&["burrow-intro", "burrow-later"]))
        );
    }

    #[test]
    fn a_name_must_match_whole() {
        // `burrow-settings` is named; neither a longer name nor a part of
        // one counts, nor the bare word outside backticks.
        let text = "## 1. Map\n\n`burrow-settings` and burrow-door, plain\n";
        assert_eq!(
            unregistered(
                text,
                &list(&["burrow-settings-door", "burrow-sett", "burrow-door"])
            ),
            Ok(list(&[
                "burrow-settings-door",
                "burrow-sett",
                "burrow-door"
            ]))
        );
        assert!(named(text).unwrap().contains("burrow-settings"));
    }

    #[test]
    fn it_fails_closed() {
        assert!(
            unregistered("# Canon\n\nNo map here.\n", &list(&["x"]))
                .unwrap_err()
                .contains("no crate map")
        );
        assert!(unregistered(CANON, &[]).is_err());
    }

    #[test]
    fn crates_are_directories_with_a_manifest() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b-crate", "a-crate", "target", "notes"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        for name in ["a-crate", "b-crate"] {
            std::fs::write(dir.path().join(name).join("Cargo.toml"), "").unwrap();
        }
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(crates(dir.path()), Ok(list(&["a-crate", "b-crate"])));
        assert!(crates(&dir.path().join("gone")).is_err());
    }
}
