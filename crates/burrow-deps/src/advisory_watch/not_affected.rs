//! What the machine has judged vulnix's name matching wrong about: CVEs in
//! another product that only shares a package's name. The flake declares
//! them, each with why (burrow.updates.advisories.notAffected), and vulnix
//! is handed them as its whitelist (`--whitelist`), so no version of the
//! package brings them back.
//!
//! An entry holds for a name, never for one version: a verdict that does
//! ("fixed in this version", "affected but below the bar") must come back
//! when the version moves, so it has no place here. vulnix reads a name
//! with a version in it as that version alone, and an entry without CVEs as
//! every CVE in the package, so the config refuses both (`Config::read`
//! fails, and with it the build that runs it and every pass).

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

/// A package's name, CVEs vulnix matches on that name alone, and why
/// they're another product's.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Declared")]
pub struct NotAffected {
    package: String,
    cves: BTreeSet<String>,
    reason: String,
}

/// An entry as the config has it, before it's checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declared {
    package: String,
    cves: Vec<String>,
    reason: String,
}

impl TryFrom<Declared> for NotAffected {
    type Error = String;

    fn try_from(d: Declared) -> Result<NotAffected, String> {
        let Declared {
            package,
            cves,
            reason,
        } = d;
        // vulnix's whitelist takes a package's name as letters, digits, `_`,
        // `.` and `-` (`*` is any package, which a name match never is).
        let name = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
        if package.is_empty() || !package.bytes().all(name) {
            return Err(format!(
                "not affected: `{package}` isn't a package's name (letters, digits, `_`, `.` and `-`)"
            ));
        }
        // vulnix reads what follows a `-` before a digit as the version,
        // and holds such an entry to that version alone.
        if let Some(at) = package
            .bytes()
            .zip(package.bytes().skip(1))
            .position(|(a, b)| a == b'-' && b.is_ascii_digit())
        {
            return Err(format!(
                "not affected: `{package}` names version `{}`; an entry holds for every version of a package, so give its name alone",
                &package[at + 1..]
            ));
        }
        if cves.is_empty() {
            return Err(format!(
                "not affected: `{package}` lists no CVEs, which vulnix reads as every one"
            ));
        }
        if let Some(bad) = cves.iter().find(|c| !cve(c)) {
            return Err(format!(
                "not affected: `{package}`: `{bad}` isn't a CVE (CVE-YYYY-NNNN)"
            ));
        }
        if reason.trim().is_empty() {
            return Err(format!(
                "not affected: `{package}` gives no reason it's another product's"
            ));
        }
        Ok(NotAffected {
            package,
            cves: cves.into_iter().collect(),
            reason,
        })
    }
}

/// CVE-YYYY-NNNN, with four digits or more after the year.
fn cve(id: &str) -> bool {
    let digits = |s: &str, min: usize| s.len() >= min && s.bytes().all(|b| b.is_ascii_digit());
    id.strip_prefix("CVE-")
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(year, n)| year.len() == 4 && digits(year, 4) && digits(n, 4))
}

/// vulnix's whitelist (TOML) for `list`: a table for each package, named
/// without a version so it holds for every one, with its CVEs and why.
/// Entries for the same package are one table, as vulnix needs.
pub fn whitelist(list: &[NotAffected]) -> String {
    let mut tables: BTreeMap<&str, (BTreeSet<&str>, Vec<&str>)> = BTreeMap::new();
    for e in list {
        let (cves, reasons) = tables.entry(&e.package).or_default();
        cves.extend(e.cves.iter().map(String::as_str));
        if !reasons.contains(&e.reason.as_str()) {
            reasons.push(&e.reason);
        }
    }
    let tables: Vec<String> = tables
        .into_iter()
        .map(|(package, (cves, reasons))| {
            format!(
                "[{}]\ncve = {}\ncomment = {}\n",
                quoted(package),
                array(cves),
                array(reasons)
            )
        })
        .collect();
    tables.join("\n")
}

fn array<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    let items: Vec<String> = items.into_iter().map(quoted).collect();
    format!("[{}]", items.join(", "))
}

/// A TOML basic string: `"` and `\` escaped, and every control character
/// as `\uXXXX`, so a reason stays on its line.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(package: &str, cves: &[&str], reason: &str) -> Result<NotAffected, String> {
        serde_json::from_value(
            serde_json::json!({ "package": package, "cves": cves, "reason": reason }),
        )
        .map_err(|e| e.to_string())
    }

    const WHY: &str = "a web app's plugin that shares the name";

    #[test]
    fn an_entry_is_a_name_without_a_version() {
        for package in [
            "gizmo",
            "gizmo-tools",
            "python3.12-gizmo",
            "lib_gizmo",
            "Gizmo",
        ] {
            assert!(entry(package, &["CVE-2099-0001"], WHY).is_ok(), "{package}");
        }
        for (package, version) in [
            ("gizmo-1.98.1", "1.98.1"),
            (
                "gizmo-1.99.1-x86_64-unknown-linux-gnu",
                "1.99.1-x86_64-unknown-linux-gnu",
            ),
            ("gizmo-tools-2", "2"),
            ("-1gizmo", "1gizmo"),
        ] {
            let e = entry(package, &["CVE-2099-0001"], WHY).unwrap_err();
            assert!(
                e.contains(&format!("`{package}` names version `{version}`")),
                "{package}: {e}"
            );
        }
        for package in [
            "",
            "*",
            "gizmo*",
            "giz mo",
            "gizmo\"",
            "[\"gizmo\"]",
            "gizmo+3",
            "gizmo/1",
        ] {
            let e = entry(package, &["CVE-2099-0001"], WHY).unwrap_err();
            assert!(e.contains("isn't a package's name"), "{package:?}: {e}");
        }
    }

    #[test]
    fn an_entry_lists_its_cves_and_why() {
        let e = entry("gizmo", &[], WHY).unwrap_err();
        assert!(e.contains("`gizmo` lists no CVEs"), "{e}");
        for bad in [
            "CVE-2099-1",
            "cve-2099-0001",
            "CVE-99-0001",
            "GHSA-xxxx",
            "CVE-2099-0001 ",
            "CVE-2099-00a1",
        ] {
            let e = entry("gizmo", &["CVE-2099-0001", bad], WHY).unwrap_err();
            assert!(e.contains(&format!("`{bad}` isn't a CVE")), "{bad}: {e}");
        }
        assert!(entry("gizmo", &["CVE-2099-12345"], WHY).is_ok());
        for blank in ["", " ", "\n\t "] {
            let e = entry("gizmo", &["CVE-2099-0001"], blank).unwrap_err();
            assert!(e.contains("`gizmo` gives no reason"), "{blank:?}: {e}");
        }
        let e = entry("gizmo", &["CVE-2099-0001"], WHY);
        assert!(e.is_ok());
        let unknown = serde_json::from_value::<NotAffected>(serde_json::json!({
            "package": "gizmo", "cves": ["CVE-2099-0001"], "reason": WHY, "version": "1.0",
        }))
        .unwrap_err();
        assert!(
            unknown.to_string().contains("unknown field `version`"),
            "{unknown}"
        );
    }

    #[test]
    fn the_whitelist_has_a_table_for_each_package() {
        let list = [
            entry("gizmo", &["CVE-2099-0002", "CVE-2099-0001"], WHY).unwrap(),
            entry(
                "orc-tools",
                &["CVE-2099-0005"],
                "say \"hi\"\\\n[\"x\"]\u{7f}",
            )
            .unwrap(),
            entry(
                "gizmo",
                &["CVE-2099-0003", "CVE-2099-0001"],
                "another product, too",
            )
            .unwrap(),
            entry("gizmo", &["CVE-2099-0004"], WHY).unwrap(),
        ];
        assert_eq!(
            whitelist(&list),
            "[\"gizmo\"]\n\
             cve = [\"CVE-2099-0001\", \"CVE-2099-0002\", \"CVE-2099-0003\", \"CVE-2099-0004\"]\n\
             comment = [\"a web app's plugin that shares the name\", \"another product, too\"]\n\
             \n\
             [\"orc-tools\"]\n\
             cve = [\"CVE-2099-0005\"]\n\
             comment = [\"say \\\"hi\\\"\\\\\\u000A[\\\"x\\\"]\\u007F\"]\n"
        );
        assert_eq!(whitelist(&[]), "");
    }
}
