//! Independent issue door. Receipts bind a request to its open cycle, so a
//! failed GitHub reply cannot replay an old allow over a newer host pause.
use crate::Config;
use burrow_door::{Door, asked, fenced};
use burrow_github::{Api, Author, Error};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    path::PathBuf,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoorConfig {
    pub repo: String,
    pub label: String,
    pub authors: Vec<Author>,
    pub state: PathBuf,
    pub settings: Config,
}

fn parse_args(text: &serde_json::Value) -> Vec<String> {
    match asked(text).as_slice() {
        [line] => line
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    }
}

fn receipt_path(state: &std::path::Path, repo: &str, number: u64, cycle: &str) -> PathBuf {
    let digest: String =
        Sha256::digest(format!("{}:{number}:{cycle}", repo.to_ascii_lowercase()).as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
    state.join(digest)
}

pub fn pass(api: &mut dyn Api, cfg: &DoorConfig) -> Result<(), Error> {
    let door = Door {
        repo: &cfg.repo,
        label: &cfg.label,
        authors: &cfg.authors,
        what: "automated work settings",
    };
    let owner_door = Door {
        repo: &cfg.repo,
        label: &cfg.label,
        authors: &cfg.settings.owners,
        what: "engine plugin changes",
    };
    fs::create_dir_all(&cfg.state).map_err(|e| e.to_string())?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cfg.state.join("lock"))
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    for issue in door.issues(api)? {
        let (text, cycle) = match door.written_cycle(api, &issue)? {
            Ok(value) => value,
            Err(_) => continue,
        };
        let args = parse_args(&text);
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let (body, reason) = if let Some(why) = crate::refused(&args) {
            (format!("Nothing changed: {why}"), "not_planned")
        } else if !crate::valid_command(&args) {
            (
                "Nothing changed. Ask show, allow OWNER/REPO, pause OWNER/REPO, landing OWNER/REPO conaryd, pipeline TIMESTAMP, back, credit BUDGET RENEWS MONTHLY RESERVE, credit off, or plugin list|show|picker|verify|install|update|remove.".into(),
                "completed",
            )
        } else if crate::plugins::is_mutation_command(&words) {
            if cfg.settings.owners.is_empty() {
                (
                    "Nothing changed: no authorized owners are configured for engine plugin changes (burrow.settings.owners)".into(),
                    "not_planned",
                )
            } else {
                // Vet opener, author, body edits, edit deletions, and title
                // renames against `cfg.settings.owners` (which may be a strict
                // subset of `cfg.authors`), and parse the request from that
                // owner-vetted snapshot so there is no TOCTOU gap.
                match owner_door.written_cycle(api, &issue)? {
                    Err(why) => (format!("Nothing changed: {why}"), "not_planned"),
                    Ok((owner_text, owner_cycle)) => {
                        let owner_args = parse_args(&owner_text);
                        let owner_words: Vec<&str> =
                            owner_args.iter().map(String::as_str).collect();
                        if !crate::valid_command(&owner_args)
                            || !crate::plugins::is_mutation_command(&owner_words)
                        {
                            continue;
                        }
                        let Some(opener_id) = issue.opener_id else {
                            continue;
                        };
                        let owner_receipt =
                            receipt_path(&cfg.state, &cfg.repo, issue.number, &owner_cycle);
                        let auth = crate::plugins::OwnerAuth {
                            id: opener_id,
                            login: issue.opener.clone(),
                            actor: format!(
                                "github:{}#{}:id:{}:{}",
                                cfg.repo, issue.number, opener_id, issue.opener
                            ),
                        };
                        match cfg.settings.request_as(&auth, &owner_receipt, &owner_args) {
                            Ok(said) => (said, "completed"),
                            Err(why) => (format!("Nothing changed: {why}"), "not_planned"),
                        }
                    }
                }
            }
        } else if crate::plugins::is_read_command(&words) {
            let receipt = receipt_path(&cfg.state, &cfg.repo, issue.number, &cycle);
            match cfg.settings.request(
                &receipt,
                &args,
                &format!("github:{}#{}:{}", cfg.repo, issue.number, issue.opener),
            ) {
                Ok(said) => (said, "completed"),
                Err(why) => (format!("Nothing changed: {why}"), "not_planned"),
            }
        } else {
            let receipt = receipt_path(&cfg.state, &cfg.repo, issue.number, &cycle);
            (
                cfg.settings.request(
                    &receipt,
                    &args,
                    &format!("github:{}#{}:{}", cfg.repo, issue.number, issue.opener),
                )?,
                "completed",
            )
        };
        door.reply(api, issue.number, &fenced(&body), reason)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use burrow_github::fake::{Fake, ok};
    use serde_json::json;

    fn github(author: &str, editor: Option<&str>, body: &str) -> Fake {
        let mut gh = Fake::default();
        let edits: Vec<_> = editor
            .into_iter()
            .map(|e| json!({"editor":burrow_github::fake::actor(e),"deletedBy":null}))
            .collect();
        gh.on(
            "GET",
            "repos/sam/box/issues",
            vec![ok(200, json!([{"number":1,"user":burrow_github::fake::actor(author)}]), &[])],
        )
        .on(
            "POST",
            "graphql",
            vec![ok(
                200,
                json!({"data":{"repository":{"issue":{
                  "id":"one", "author":burrow_github::fake::actor(author),"title":"settings","body":body,
                  "openCycle":{"nodes":[]},
                  "userContentEdits":{"totalCount":edits.len(),"nodes":edits},
                  "timelineItems":{"totalCount":0,"nodes":[]}
                }}}}),
                &[],
            )],
        )
        .on(
            "POST",
            "repos/sam/box/issues/1/comments",
            vec![ok(201, json!({}), &[])],
        )
        .on(
            "PATCH",
            "repos/sam/box/issues/1",
            vec![ok(200, json!({}), &[])],
        );
        gh
    }

    #[test]
    fn only_authorized_requests_change_admission() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DoorConfig {
            repo: "sam/box".into(),
            label: "settings".into(),
            authors: vec![burrow_github::fake::author("sam")],
            state: dir.path().join("door"),
            settings: Config {
                overlay: dir.path().join("overlay.json"),
                allowed: vec!["sam/code".into()],
                pipeline_repos: vec![],
                ..Default::default()
            },
        };
        for (author, editor) in [("outsider", None), ("sam", Some("outsider"))] {
            pass(&mut github(author, editor, "pause sam/code"), &cfg).unwrap();
            assert!(cfg.settings.allows("sam/code").unwrap());
        }
        pass(&mut github("sam", None, "pause sam/code"), &cfg).unwrap();
        assert!(!cfg.settings.allows("sam/code").unwrap());
        cfg.settings
            .command(&["allow".into(), "sam/code".into()], "host")
            .unwrap();
        pass(&mut github("sam", None, "pause sam/code"), &cfg).unwrap();
        assert!(
            cfg.settings.allows("sam/code").unwrap(),
            "duplicate delivery cannot replay a pause either"
        );
        pass(&mut github("sam", None, "bad request"), &cfg).unwrap();
        assert!(cfg.settings.allows("sam/code").unwrap());
    }

    #[test]
    fn a_pr_handed_to_the_steward_is_refused() {
        // The steward is gone (burrow#1310): even its authors' ask hands
        // nothing over, and the door's answer says why.
        let dir = tempfile::tempdir().unwrap();
        let cfg = DoorConfig {
            repo: "sam/box".into(),
            label: "settings".into(),
            authors: vec![burrow_github::fake::author("sam")],
            state: dir.path().join("door"),
            settings: Config {
                overlay: dir.path().join("overlay.json"),
                ..Default::default()
            },
        };
        let ask = format!("land sam/game#4 {}", "d".repeat(40));
        let mut api = github("sam", None, &ask);
        pass(&mut api, &cfg).unwrap();
        assert!(cfg.settings.decision("sam/game").unwrap().handed.is_empty());
        assert!(!cfg.settings.allows("sam/game").unwrap());
        let said: Vec<String> = api
            .asked("POST")
            .iter()
            .filter(|a| a.1.ends_with("/comments"))
            .filter_map(|a| a.2.as_ref().map(ToString::to_string))
            .collect();
        assert!(
            said.iter().any(|c| c.contains("the steward is gone")),
            "{said:?}"
        );
    }
}
