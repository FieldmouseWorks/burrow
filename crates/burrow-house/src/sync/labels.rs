//! The labels a pass keeps in each repo, as burrow sets them
//! (modules/house.nix's `labels`: the pipeline's own, from
//! burrow.autoland.labels): one that's missing is made, one whose colour or
//! description has drifted is put back, and a retired one is deleted once
//! no open issue or PR carries it. Every other label is the repo's own and
//! left as it is. GitHub matches label names in any case, and so does this.

use burrow_github::{Api, Error};
use serde::Deserialize;

use super::github;

/// A label as burrow sets it, or as a repo has it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Label {
    pub name: String,
    /// Six hex digits, as GitHub keeps it: no `#`.
    pub color: String,
    /// "" for none.
    pub description: String,
}

/// What one repo's labels need.
#[derive(Debug, PartialEq, Eq)]
pub enum Change<'a> {
    /// Missing: made as burrow sets it.
    Make(&'a Label),
    /// Drifted: put back, by the name as the repo spells it.
    Fix { have: &'a Label, want: &'a Label },
    /// Retired and still there, by the name as the repo spells it.
    Retire(&'a str),
}

/// What `have`, a repo's labels, needs to keep `want` as burrow sets them
/// and be rid of the `retired` ones. Nothing for a label it doesn't name.
pub fn changes<'a>(have: &'a [Label], want: &'a [Label], retired: &[String]) -> Vec<Change<'a>> {
    let find = |name: &str| have.iter().find(|h| h.name.eq_ignore_ascii_case(name));
    let mut out = Vec::new();
    for w in want {
        match find(&w.name) {
            None => out.push(Change::Make(w)),
            Some(h) if drifted(h, w) => out.push(Change::Fix { have: h, want: w }),
            Some(_) => {}
        }
    }
    out.extend(
        retired
            .iter()
            .filter_map(|r| find(r))
            .map(|h| Change::Retire(&h.name)),
    );
    out
}

/// GitHub answers a colour in lower case whatever it was given.
fn drifted(have: &Label, want: &Label) -> bool {
    !have.color.eq_ignore_ascii_case(&want.color) || have.description != want.description
}

/// What drifted, for the journal.
fn drift(have: &Label, want: &Label) -> String {
    let mut what = Vec::new();
    if !have.color.eq_ignore_ascii_case(&want.color) {
        what.push(format!("colour {} -> {}", have.color, want.color));
    }
    if have.description != want.description {
        what.push(format!(
            "description {:?} -> {:?}",
            have.description, want.description
        ));
    }
    what.join(", ")
}

/// One repo's labels to keep.
pub struct Keep<'a> {
    pub repo: &'a str,
    pub want: &'a [Label],
    pub retired: &'a [String],
    /// Only say what it would do.
    pub dry: bool,
}

/// Brings the repo's labels in line, each thing it does (or, dry, would
/// do) said in `said`. With no labels to keep or retire it asks GitHub
/// nothing. It stops at the first call that fails, with GitHub's error as
/// it came (a rate limit's says when it lifts); the next pass reads the
/// labels again and goes on from there.
pub fn keep(api: &mut dyn Api, k: &Keep, said: &mut Vec<String>) -> Result<(), Error> {
    if k.want.is_empty() && k.retired.is_empty() {
        return Ok(());
    }
    let have = github::labels(api, k.repo)?;
    for change in changes(&have, k.want, k.retired) {
        match change {
            Change::Make(want) if k.dry => said.push(format!("would make label {:?}", want.name)),
            Change::Make(want) => {
                github::make_label(api, k.repo, want)?;
                said.push(format!("made label {:?}", want.name));
            }
            Change::Fix { have, want } => {
                let what = drift(have, want);
                if k.dry {
                    said.push(format!("would put label {:?} back ({what})", have.name));
                } else {
                    github::fix_label(api, k.repo, &have.name, want)?;
                    said.push(format!("put label {:?} back ({what})", have.name));
                }
            }
            Change::Retire(name) => match github::labelled(api, k.repo, name)? {
                Some(n) => said.push(format!(
                    "kept retired label {name:?}: #{n} still carries it"
                )),
                None if k.dry => said.push(format!("would delete retired label {name:?}")),
                None => {
                    github::delete_label(api, k.repo, name)?;
                    said.push(format!("deleted retired label {name:?}"));
                }
            },
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(name: &str, color: &str, description: &str) -> Label {
        Label {
            name: name.into(),
            color: color.into(),
            description: description.into(),
        }
    }

    #[test]
    fn only_what_burrow_names_and_differs_changes() {
        let want = [
            label("hold", "fbca04", "Paused"),
            label("first", "0e8a16", "Goes first"),
            label("waiting: CI", "c5def5", "Waits for CI"),
            label("needs-owner", "b60205", "Waits for the owner"),
        ];
        let have = [
            // Another case, and the colour as someone typed it: the same.
            label("Hold", "FBCA04", "Paused"),
            // Its colour drifted.
            label("first", "ffffff", "Goes first"),
            // Its description drifted (GitHub's null is "").
            label("waiting: CI", "c5def5", ""),
            // The repo's own, and a retired one.
            label("bug", "d73a4a", "Something isn't working"),
            label("Waiting: Reviewer", "c5def5", "old"),
        ];
        let retired = ["waiting: reviewer".to_string(), "gone".to_string()];
        assert_eq!(
            changes(&have, &want, &retired),
            [
                Change::Fix {
                    have: &have[1],
                    want: &want[1]
                },
                Change::Fix {
                    have: &have[2],
                    want: &want[2]
                },
                Change::Make(&want[3]),
                Change::Retire("Waiting: Reviewer"),
            ]
        );
        assert_eq!(
            drift(&have[2], &want[2]),
            r#"description "" -> "Waits for CI""#
        );
        assert_eq!(drift(&have[1], &want[1]), "colour ffffff -> 0e8a16");
        // Once they're all as burrow has them, nothing.
        let kept: Vec<Label> = want.iter().cloned().chain([have[3].clone()]).collect();
        assert_eq!(changes(&kept, &want, &retired), []);
    }

    /// GitHub's answer to a POST for a label that's there.
    fn exists() -> serde_json::Value {
        serde_json::json!({
            "message": "Validation Failed",
            "errors": [{"resource": "Label", "code": "already_exists", "field": "name"}],
        })
    }

    #[test]
    fn a_label_made_since_the_listing_is_put_back_instead() {
        use burrow_github::fake::{Fake, ok};
        let want = [label("waiting: CI", "c5def5", "Waits for CI")];
        let mut gh = Fake::default();
        gh.on(
            "GET",
            "repos/sam/a/labels",
            vec![ok(200, serde_json::json!([]), &[])],
        )
        .on("POST", "repos/sam/a/labels", vec![ok(422, exists(), &[])])
        .on(
            "PATCH",
            "repos/sam/a/labels/",
            vec![ok(200, serde_json::json!({}), &[])],
        );
        let mut said = Vec::new();
        let k = Keep {
            repo: "sam/a",
            want: &want,
            retired: &[],
            dry: false,
        };
        keep(&mut gh, &k, &mut said).unwrap();
        let asked: Vec<(&str, &str)> = gh
            .asked
            .iter()
            .map(|(m, p, _, _)| (m.as_str(), p.as_str()))
            .collect();
        assert_eq!(
            asked,
            [
                ("GET", "repos/sam/a/labels?per_page=100"),
                ("POST", "repos/sam/a/labels"),
                ("PATCH", "repos/sam/a/labels/waiting%3A%20CI"),
            ]
        );
        assert_eq!(
            gh.asked[2].2,
            Some(serde_json::json!({"color": "c5def5", "description": "Waits for CI"}))
        );
        assert_eq!(said, [r#"made label "waiting: CI""#]);

        // Any other refusal is the repo's failure, as GitHub said it.
        let mut gh = Fake::default();
        let invalid = serde_json::json!({"message": "Validation Failed", "errors": [{"code": "invalid", "field": "color"}]});
        gh.on(
            "GET",
            "repos/sam/a/labels",
            vec![ok(200, serde_json::json!([]), &[])],
        )
        .on("POST", "repos/sam/a/labels", vec![ok(422, invalid, &[])]);
        let e = keep(&mut gh, &k, &mut Vec::new()).unwrap_err();
        assert!(
            e.why.starts_with("POST repos/sam/a/labels: HTTP 422: "),
            "{e}"
        );
        assert!(gh.asked("PATCH").is_empty());
        assert_eq!(e.retry_at, None);
    }
}
