//! I8, one owner per rule (docs/CANON.md): every crate in a repo's `crates/`
//! is accounted for in its canon's `### Crate map` subsection of §1, so a new
//! crate can't arrive without saying which subsystem owns it and what it may
//! never duplicate. The repo's own test holds its tree to this
//! (tests/canon.rs); here is what counts as named.
//!
//! A crate is named when §1's `### Crate map` subsection (within `## 1.`
//! and from `### Crate map` to the next `### `, `## `, or `# ` heading) has its
//! exact name in backticks. A name elsewhere in the canon — including §1's
//! subsystem summary table or `### Forbidden to duplicate`, or a `### Crate
//! map` outside §1 — or one that only contains it (`burrow-settings-door` for
//! `burrow-settings`), doesn't count.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

/// The canon, from the repo's root.
pub const CANON: &str = "docs/CANON.md";

/// How section 1's heading starts.
pub const SECTION: &str = "## 1.";

/// The crate map's exact subsection heading inside section 1.
pub const MAP: &str = "### Crate map";

/// The names section 1's crate map subsection of `canon` gives in backticks,
/// or why it has no crate map.
pub fn named(canon: &str) -> Result<BTreeSet<String>, String> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"`([A-Za-z0-9][A-Za-z0-9_-]*)`").expect("the name pattern compiles")
    });
    let mut section = canon.lines().skip_while(|l| !l.starts_with(SECTION));
    if section.next().is_none() {
        return Err(format!(
            "{CANON} has no crate map: no section starting '{SECTION}'"
        ));
    }
    let mut map = section
        .take_while(|l| !l.starts_with("## ") && !l.starts_with("# "))
        .skip_while(|l| l.trim_end() != MAP);
    if map.next().is_none() {
        return Err(format!(
            "{CANON} has no crate map: no '{MAP}' heading in '{SECTION}'"
        ));
    }
    let mut names = BTreeSet::new();
    for line in map.take_while(|l| !l.starts_with("### ")) {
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

/// The crates `canon`'s crate map subsection doesn't name. It fails closed:
/// a canon with no crate map subsection, or no crates at all (a path gone
/// wrong), is an error, never a pass.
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

    const CANON: &str = "# Canon\n\nIntro names `burrow-intro`.\n\n## 1. System map\n\n| # | Subsystem | Target |\n|---|---|---|\n| S4 | Policy | `burrow-summary` |\n\n### Three repositories, one seam\n\n- Seam names `burrow-seam`.\n\n### Crate map\n\n| Target | Absorbs |\n|---|---|\n| `burrow-settings` | `burrow-grants`, `burrow-door` |\n\nDeleted: `burrow-old`.\n\n### Forbidden to duplicate\n\nForbidden table names `burrow-forbidden`.\n\n## 2. Invariants\n\nNames `burrow-later` too.\n";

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
    fn only_crate_map_counts() {
        // Named before §1, in §1 prose/summary outside `### Crate map`, in a
        // later §1 subsection (`### Forbidden to duplicate`), or after §1: still
        // unregistered.
        assert_eq!(
            unregistered(
                CANON,
                &list(&[
                    "burrow-intro",
                    "burrow-summary",
                    "burrow-seam",
                    "burrow-forbidden",
                    "burrow-later",
                ])
            ),
            Ok(list(&[
                "burrow-intro",
                "burrow-summary",
                "burrow-seam",
                "burrow-forbidden",
                "burrow-later",
            ]))
        );
    }

    #[test]
    fn a_name_must_match_whole() {
        // `burrow-settings` is named; neither a longer name nor a part of
        // one counts, nor the bare word outside backticks.
        let text =
            "## 1. System map\n\n### Crate map\n\n`burrow-settings` and burrow-door, plain\n";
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
        for bad in [
            // 1. No ## 1. at all (even if ### Crate map exists at top level).
            "# Canon\n\n### Crate map\n\n`x`\n",
            // 2. ## 1. present with no ### Crate map.
            "# Canon\n\n## 1. System map\n\nNo crate map subsection here.\n",
            // 3. ### Crate map appears only before ## 1.
            "# Canon\n\n### Crate map\n\n`x`\n\n## 1. System map\n\n## 2. Invariants\n",
            // 4. ### Crate map moved out of §1 into ## 2.
            "# Canon\n\n## 1. System map\n\n## 2. Invariants\n\n### Crate map\n\n`x`\n",
            // 5. Prefix lookalike in ## 1. does not match.
            "# Canon\n\n## 1. System map\n\n### Crate map notes\n\n`x`\n",
        ] {
            assert!(
                unregistered(bad, &list(&["x"]))
                    .unwrap_err()
                    .contains("no crate map"),
                "expected no crate map error for:\n{bad}"
            );
        }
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
