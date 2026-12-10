//! Independent issue door. Receipts bind a request to its open cycle, so a
//! failed GitHub reply cannot replay an old allow over a newer host pause.
use crate::Config;
use burrow_github::door::{Door, asked, fenced};
use burrow_github::{Api, Author, Error};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    path::PathBuf,
};

#[derive(Deserialize, Serialize)]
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

/// The list's etag from the last pass that finished, and the configuration
/// it was read under: a pass under another one (new authors, say) lists
/// again in full.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Listed {
    etag: String,
    config: String,
}

fn digest(cfg: &DoorConfig) -> String {
    let body = serde_json::to_vec(cfg).unwrap_or_default();
    Sha256::digest(&body)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The etag to ask with: none when there's no finished pass to compare to.
fn listed(cfg: &DoorConfig) -> Option<String> {
    let bytes = fs::read(cfg.state.join("listed.json")).ok()?;
    let listed: Listed = serde_json::from_slice(&bytes).ok()?;
    (listed.config == digest(cfg)).then_some(listed.etag)
}

/// An engine plugin change: asked again of the owners alone, the request
/// read from what they wrote, or None when it isn't one of theirs to answer.
fn owner_change(
    api: &mut dyn Api,
    cfg: &DoorConfig,
    owner_door: &Door,
    issue: &burrow_github::door::Issue,
) -> Result<Option<(String, &'static str)>, Error> {
    if cfg.settings.owners.is_empty() {
        return Ok(Some((
            "Nothing changed: no authorized owners are configured for engine plugin changes (burrow.settings.owners)".into(),
            "not_planned",
        )));
    }
    // Vet opener, author, body edits, edit deletions, and title renames
    // against `cfg.settings.owners` (which may be a strict subset of
    // `cfg.authors`), and parse the request from that owner-vetted snapshot
    // so there is no TOCTOU gap.
    let (owner_text, owner_cycle) = match owner_door.written_cycle(api, issue)? {
        Err(why) => return Ok(Some((format!("Nothing changed: {why}"), "not_planned"))),
        Ok(written) => written,
    };
    let owner_args = parse_args(&owner_text);
    let owner_words: Vec<&str> = owner_args.iter().map(String::as_str).collect();
    if !crate::valid_command(&owner_args) || !crate::plugins::is_mutation_command(&owner_words) {
        return Ok(None);
    }
    let Some(opener_id) = issue.opener_id else {
        return Ok(None);
    };
    let owner_receipt = receipt_path(&cfg.state, &cfg.repo, issue.number, &owner_cycle);
    let auth = crate::plugins::OwnerAuth {
        id: opener_id,
        login: issue.opener.clone(),
        actor: format!(
            "github:{}#{}:id:{}:{}",
            cfg.repo, issue.number, opener_id, issue.opener
        ),
    };
    Ok(Some(
        match cfg.settings.request_as(&auth, &owner_receipt, &owner_args) {
            Ok(said) => (said, "completed"),
            Err(why) => (format!("Nothing changed: {why}"), "not_planned"),
        },
    ))
}

/// One pass, asking GitHub's list only if it changed since the last pass
/// that finished (burrow#1693): an idle door costs a "not modified", which
/// costs no quota. The off switch works through it with the pipeline down.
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
    let Some(listing) = door.issues_since(api, listed(cfg).as_deref())? else {
        return Ok(());
    };
    for issue in listing.issues {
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
                "Nothing changed. Ask show, set NAME VALUE --why TEXT, unset NAME --why TEXT, allow OWNER/REPO, pause OWNER/REPO, landing OWNER/REPO conaryd, pipeline off|train|proofs|review|jobs|stop|start|status [--why TEXT], pipeline TIMESTAMP, back, credit BUDGET RENEWS MONTHLY RESERVE, credit off, or plugin list|show|picker|verify|install|update|remove.".into(),
                "completed",
            )
        } else if crate::plugins::is_mutation_command(&words) {
            match owner_change(api, cfg, &owner_door, &issue)? {
                Some(answer) => answer,
                None => continue,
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
        } else if crate::set::ask(&words).is_some() {
            // Refused by what's in force now: answered, so one refusal
            // doesn't hold up every later request.
            let receipt = receipt_path(&cfg.state, &cfg.repo, issue.number, &cycle);
            match cfg.settings.set_refusal(&receipt, &args)? {
                Some(why) => (format!("Nothing changed: {why}"), "not_planned"),
                None => (
                    cfg.settings.request(
                        &receipt,
                        &args,
                        &format!("github:{}#{}:{}", cfg.repo, issue.number, issue.opener),
                    )?,
                    "completed",
                ),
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
    // Only after every issue was answered or passed over: a pass that
    // failed partway lists again in full.
    let path = cfg.state.join("listed.json");
    match listing.etag {
        Some(etag) => {
            let listed = Listed {
                etag,
                config: digest(cfg),
            };
            let body = serde_json::to_vec(&listed).map_err(|e| e.to_string())?;
            burrow_process::durable::write_private(&path, body).map_err(|e| e.to_string())?;
        }
        None => match fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string().into()),
            _ => {}
        },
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
                pipeline: dir.path().join("pipeline.json"),
                allowed: vec!["sam/code".into()],
                pipeline_repos: vec![],
                ..Default::default()
            },
        };
        crate::pipeline::seed(&cfg.settings.pipeline, crate::pipeline::Level::Jobs).unwrap();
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
    fn the_door_turns_the_pipeline_off_and_on_for_its_authors_alone() {
        use crate::pipeline::{Level, seed};
        let dir = tempfile::tempdir().unwrap();
        let cfg = DoorConfig {
            repo: "sam/box".into(),
            label: "settings".into(),
            authors: vec![burrow_github::fake::author("sam")],
            state: dir.path().join("door"),
            settings: Config {
                overlay: dir.path().join("overlay.json"),
                pipeline: dir.path().join("pipeline.json"),
                ..Default::default()
            },
        };
        seed(&cfg.settings.pipeline, Level::Jobs).unwrap();
        pass(&mut github("outsider", None, "pipeline off"), &cfg).unwrap();
        assert_eq!(cfg.settings.level(), Level::Jobs);
        let mut api = github("sam", None, "pipeline stop --why fixing it");
        pass(&mut api, &cfg).unwrap();
        assert_eq!(cfg.settings.level(), Level::Off);
        let said: Vec<String> = api
            .asked("POST")
            .iter()
            .filter(|a| a.1.ends_with("/comments"))
            .filter_map(|a| a.2.as_ref().map(ToString::to_string))
            .collect();
        assert!(
            said.iter().any(|c| c.contains("The pipeline is off")),
            "{said:?}"
        );
        cfg.settings
            .command(&["pipeline".into(), "train".into()], "host")
            .unwrap();
        pass(&mut github("sam", None, "pipeline stop"), &cfg).unwrap();
        assert_eq!(
            cfg.settings.level(),
            Level::Train,
            "a duplicate delivery can't replay a stop over a newer level"
        );
    }

    #[test]
    fn an_unchanged_list_is_asked_only_whether_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DoorConfig {
            repo: "sam/box".into(),
            label: "settings".into(),
            authors: vec![burrow_github::fake::author("sam")],
            state: dir.path().join("door"),
            settings: Config {
                overlay: dir.path().join("overlay.json"),
                ..Default::default()
            },
        };
        let mut gh = Fake::default();
        gh.on(
            "GET",
            "repos/sam/box/issues",
            vec![
                ok(200, json!([]), &[("etag", "W/\"one\"")]),
                ok(304, serde_json::Value::Null, &[]),
                ok(200, json!([]), &[]),
            ],
        );
        for _ in 0..2 {
            pass(&mut gh, &cfg).unwrap();
        }
        cfg.authors.push(burrow_github::fake::author("kim"));
        pass(&mut gh, &cfg).unwrap();
        let etags: Vec<Option<&str>> = gh.asked("GET").iter().map(|a| a.3.as_deref()).collect();
        assert_eq!(
            etags,
            [None, Some("W/\"one\""), None],
            "a new configuration lists in full"
        );
        assert!(
            !cfg.state.join("listed.json").exists(),
            "a list with no etag keeps none"
        );
    }

    /// What the door's 30s timer costs while nothing changes (burrow#1693):
    /// one conditional GET a pass, answered "not modified" at no quota, and
    /// nothing read past it or written.
    #[test]
    fn an_idle_pass_is_one_not_modified_answer_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DoorConfig {
            repo: "sam/box".into(),
            label: "settings".into(),
            authors: vec![burrow_github::fake::author("sam")],
            state: dir.path().join("door"),
            settings: Config {
                overlay: dir.path().join("overlay.json"),
                pipeline: dir.path().join("pipeline.json"),
                ..Default::default()
            },
        };
        let mut gh = Fake::default();
        gh.on(
            "GET",
            "repos/sam/box/issues",
            vec![
                ok(200, json!([]), &[("etag", "W/\"one\"")]),
                ok(304, serde_json::Value::Null, &[]),
                ok(304, serde_json::Value::Null, &[]),
            ],
        );
        pass(&mut gh, &cfg).unwrap();
        let listed = cfg.state.join("listed.json");
        let kept = fs::read(&listed).unwrap();
        let stamp = fs::metadata(&listed).unwrap().modified().unwrap();
        for _ in 0..2 {
            pass(&mut gh, &cfg).unwrap();
        }
        assert_eq!(gh.asked("GET").len(), 3, "one GET a pass, no other page");
        for method in ["POST", "PATCH", "PUT", "DELETE"] {
            assert!(gh.asked(method).is_empty(), "an idle pass asks no {method}");
        }
        assert_eq!(fs::read(&listed).unwrap(), kept);
        assert_eq!(fs::metadata(&listed).unwrap().modified().unwrap(), stamp);
        assert!(!cfg.settings.overlay.exists(), "nor changes the settings");
        assert!(
            !cfg.settings.reconcile_wake().exists(),
            "nor wakes the policy"
        );
    }

    /// What the door said on its one issue, and how it closed it.
    fn answer(api: &Fake) -> (String, String) {
        let said = api
            .asked("POST")
            .iter()
            .filter(|a| a.1.ends_with("/comments"))
            .filter_map(|a| a.2.as_ref().map(ToString::to_string))
            .collect();
        let closed = api
            .asked("PATCH")
            .iter()
            .filter_map(|a| a.2.as_ref().map(|b| b["state_reason"].to_string()))
            .collect();
        (said, closed)
    }

    #[test]
    fn a_set_is_written_for_the_doors_authors_and_a_refused_one_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DoorConfig {
            repo: "sam/box".into(),
            label: "settings".into(),
            authors: vec![burrow_github::fake::author("sam")],
            state: dir.path().join("door"),
            settings: Config {
                overlay: dir.path().join("overlay.json"),
                pipeline: dir.path().join("pipeline.json"),
                allowed: vec!["sam/code".into()],
                conaryd: vec!["sam/box".into()],
                ..Default::default()
            },
        };
        crate::pipeline::seed(&cfg.settings.pipeline, crate::pipeline::Level::Jobs).unwrap();
        let pause = r#"set settings.repositoryOverrides {"sam/code": false} --why its CI is red"#;
        pass(&mut github("outsider", None, pause), &cfg).unwrap();
        assert!(cfg.settings.allows("sam/code").unwrap());
        let mut api = github("sam", None, pause);
        pass(&mut api, &cfg).unwrap();
        assert!(!cfg.settings.allows("sam/code").unwrap());
        let (said, closed) = answer(&api);
        assert!(
            said.contains(r#"settings.repositoryOverrides is {\"sam/code\":false}"#),
            "{said}"
        );
        assert!(closed.contains("completed"), "{closed}");
        // Delivered again after the host undid it: the answer it was
        // given, and the newer setting stays.
        cfg.settings
            .command(&["allow".into(), "sam/code".into()], "host")
            .unwrap();
        let mut api = github("sam", None, pause);
        pass(&mut api, &cfg).unwrap();
        assert_eq!(answer(&api).0, said);
        assert!(cfg.settings.allows("sam/code").unwrap());

        // Refused by the schema, or by what the overlay holds: each is
        // answered, the pass goes on, and nothing changes.
        cfg.settings
            .command(
                &["landing".into(), "sam/box".into(), "conaryd".into()],
                "host",
            )
            .unwrap();
        let kept = fs::read(&cfg.settings.overlay).unwrap();
        for (i, (body, why)) in [
            ("set autoland.rounds 3 --why more", crate::schema::NIX),
            ("unset settings.landing --why x", "can't be handed back"),
        ]
        .into_iter()
        .enumerate()
        {
            // A request of its own, not the one answered above.
            cfg.state = dir.path().join(format!("door-{i}"));
            let mut api = github("sam", None, body);
            pass(&mut api, &cfg).unwrap();
            let (said, closed) = answer(&api);
            assert!(
                said.contains("Nothing changed: ") && said.contains(why),
                "{said}"
            );
            assert!(closed.contains("not_planned"), "{closed}");
            assert_eq!(fs::read(&cfg.settings.overlay).unwrap(), kept);
        }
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
