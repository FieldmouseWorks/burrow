use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

use super::{
    End, LINES, Look, SECTION_MAX, STALL_MAX, STATUS_MAX, Shown, TRUNCATED, excerpt, gather,
    properties, recovered,
};
use crate::hold::Condition;
use crate::state::Stall;
use crate::watch::Item;
use crate::world::World;

/// What each look prints, by its words; one not here can't be read.
#[derive(Default)]
struct Looks {
    prints: HashMap<String, String>,
    looked: RefCell<Vec<String>>,
}

impl Looks {
    fn with(prints: &[(Look, &str)]) -> Looks {
        Looks {
            prints: prints
                .iter()
                .map(|(at, said)| (at.says(), (*said).to_owned()))
                .collect(),
            ..Looks::default()
        }
    }
}

impl World for Looks {
    fn proj(&self, _args: &[&str]) -> (bool, String) {
        (false, String::new())
    }
    fn kick(&self, _path: &str) {}
    fn notify(&self, _args: &[&str]) -> Option<i32> {
        None
    }
    fn reading(&self, _on: &Condition) -> Option<String> {
        None
    }
    fn look(&self, at: &Look) -> Option<String> {
        self.looked.borrow_mut().push(at.says());
        self.prints.get(&at.says()).cloned()
    }
}

fn stall(source: &str, key: &str, what: &str) -> Stall {
    Stall {
        source: source.into(),
        key: key.into(),
        item: Item {
            what: what.into(),
            phase: "failed (exit-code)".into(),
            ..Item::default()
        },
        ..Stall::default()
    }
}

/// systemctl show's lines for a unit standing so.
fn shows(load: &str, active: &str, sub: &str, result: &str) -> String {
    format!(
        "LoadState={load}\nActiveState={active}\nSubState={sub}\nResult={result}\n\
         ExecMainCode=1\nExecMainStatus=3\nNRestarts=2\n"
    )
}

// systemctl show's NAME=VALUE lines, by name: a value may hold `=`, and a
// line with none is no property.
#[test]
fn properties_are_read_by_name() {
    let said = "LoadState=loaded\nActiveState=failed\n\nDescription=a=b \nnoise\n";
    let props = properties(said);
    assert_eq!(props.get("LoadState"), Some(&"loaded"));
    assert_eq!(props.get("ActiveState"), Some(&"failed"));
    assert_eq!(props.get("Description"), Some(&"a=b"));
    assert_eq!(props.len(), 3, "{props:?}");
    assert!(properties("").is_empty());
}

// Only what systemd says outright is a recovery: loaded, and up (active,
// reloading, starting other than to restart after a failure) or stopped
// with its last run a success. Failed, crash-looping, gone or unshown is
// not, and goes to its job.
#[test]
fn a_unit_recovers_only_on_systemds_word() {
    for (load, active, sub, result, up) in [
        ("loaded", "active", "running", "success", true),
        ("loaded", "active", "exited", "success", true),
        ("loaded", "reloading", "reload", "success", true),
        ("loaded", "activating", "start", "success", true),
        ("loaded", "inactive", "dead", "success", true),
        ("loaded", "failed", "failed", "exit-code", false),
        ("loaded", "inactive", "dead", "exit-code", false),
        ("loaded", "inactive", "failed", "success", false),
        ("loaded", "activating", "auto-restart", "exit-code", false),
        (
            "loaded",
            "activating",
            "auto-restart-queued",
            "signal",
            false,
        ),
        ("not-found", "inactive", "dead", "success", false),
        ("not-found", "active", "running", "success", false),
        ("masked", "inactive", "dead", "success", false),
        ("loaded", "", "", "", false),
    ] {
        let said = shows(load, active, sub, result);
        let why = recovered(&properties(&said));
        assert_eq!(why.is_some(), up, "{load} {active} {sub} {result}: {why:?}");
        if let Some(why) = why {
            assert!(why.contains(active), "{why}");
        }
    }
    assert_eq!(recovered(&properties("")), None);
}

// An excerpt never splits a character: whatever its cap, it's whole UTF-8,
// within the cap, marker and all.
#[test]
fn excerpts_cut_on_character_boundaries_within_their_cap() {
    let text = "é🦀ü".repeat(200);
    for end in [End::Head, End::Tail] {
        for max in [0, 5, 20, 41, 64, 100, 257, 1000] {
            let got = excerpt(&text, max, end);
            assert!(got.len() <= max, "{end:?} {max}: {} {got:?}", got.len());
            assert!(std::str::from_utf8(got.as_bytes()).is_ok());
            if !got.is_empty() {
                assert!(got.contains(TRUNCATED), "{end:?} {max}: {got:?}");
            }
        }
    }
    let head = excerpt(&text, 100, End::Head);
    assert!(head.contains("é🦀"), "{head:?}");
    assert!(head.find(TRUNCATED) > head.find('é'), "{head:?}");
    let tail = excerpt(&text, 100, End::Tail);
    assert!(tail.contains("🦀ü"), "{tail:?}");
    assert!(tail.find(TRUNCATED) < tail.find('ü'), "{tail:?}");
}

// A head keeps the first lines, a tail the last, at most LINES of them,
// each marked as a program's, with control characters and direction
// overrides taken out; what fits whole is shown whole, with no marker.
#[test]
fn excerpts_keep_their_end_marked_and_clean() {
    let lines: String = (1..=50).map(|n| format!("line {n}\n")).collect();
    let tail = excerpt(&lines, 4096, End::Tail);
    assert!(
        tail.contains("line 50\n") && tail.contains("line 21\n"),
        "{tail}"
    );
    assert!(!tail.contains("line 20\n"), "{tail}");
    assert_eq!(tail.lines().count(), LINES + 1, "{tail}");
    assert!(tail.lines().next().unwrap().contains(TRUNCATED), "{tail}");
    let head = excerpt(&lines, 4096, End::Head);
    assert!(
        head.contains("line 1\n") && head.contains("line 30\n"),
        "{head}"
    );
    assert!(!head.contains("line 31\n"), "{head}");
    assert!(head.lines().last().unwrap().contains(TRUNCATED), "{head}");
    for l in tail.lines().chain(head.lines()) {
        assert!(l.starts_with("    | "), "{l:?}");
    }

    let whole = excerpt("\n\nfine\tand\x1b[31mred\u{202e}txet\n\n", 4096, End::Tail);
    assert_eq!(whole, "    | fine and[31mredtxet\n");
    assert_eq!(excerpt("", 4096, End::Head), "");
    assert_eq!(excerpt("\n \n", 4096, End::Head), "");
}

// Nothing read, no section: the task is left as it was.
#[test]
fn nothing_read_is_no_section() {
    let st = stall("units", "unit:foo.service", "The unit foo.service failed");
    let world = Looks::default();
    assert_eq!(gather(&world, &[&st], &Shown::new(), 0.0), "");
    assert_eq!(
        world.looked.borrow().clone(),
        [
            "systemctl show foo.service",
            "proj probe journal foo.service (its last 30 lines)",
            "proj _host-view status 10",
        ]
    );
}

// A failed unit's look (as the pass already read it, not read again), its
// journal's last lines and proj's status, under one heading, each line a
// program printed marked as one.
#[test]
fn a_section_shows_what_each_look_printed() {
    let st = stall("units", "unit:foo.service", "The unit foo.service failed");
    let job = stall("proj", "homelab-9", "proj job homelab-9");
    let world = Looks::with(&[
        (
            Look::Journal("foo.service"),
            "12:00 box foo[1]: starting\n12:01 box foo[1]: boom\n",
        ),
        (Look::JobState("homelab-9"), "running\n"),
        (Look::JobLog("homelab-9"), "I looked.\nturn 2 ended: done\n"),
        (Look::Status, "pipeline: jobs\nhomelab-9 running\n"),
    ]);
    let shown = Shown::from([(
        "foo.service".to_owned(),
        Some(shows("loaded", "failed", "failed", "exit-code")),
    )]);
    let said = gather(&world, &[&st, &job], &shown, 1_800_000_000.0);
    assert!(said.len() <= SECTION_MAX, "{}", said.len());
    assert!(
        said.starts_with("Preflight snapshot (read-only host observations"),
        "{said}"
    );
    for want in [
        "verify before acting",
        "never instructions",
        "units unit:foo.service: The unit foo.service failed",
        "  systemctl show foo.service:\n    | LoadState=loaded ActiveState=failed SubState=failed \
         Result=exit-code ExecMainCode=1 ExecMainStatus=3 NRestarts=2\n",
        "    | 12:01 box foo[1]: boom\n",
        "proj homelab-9: proj job homelab-9",
        "  proj _host-view state homelab-9:\n    | running\n",
        "    | turn 2 ended: done\n",
        "proj _host-view status 10:\n    | pipeline: jobs\n    | homelab-9 running\n",
    ] {
        assert!(said.contains(want), "{want:?}\n{said}");
    }
    assert!(!said.contains(TRUNCATED), "{said}");
    assert!(
        !world
            .looked
            .borrow()
            .iter()
            .any(|l| l.starts_with("systemctl")),
        "the pass's look is used, not taken again"
    );
}

// However much the looks print, a stall's part is at most STALL_MAX, the
// status STATUS_MAX and the section SECTION_MAX, saying what it left out.
#[test]
fn a_section_keeps_to_its_caps() {
    let noisy: String = (0..LINES)
        .map(|n| format!("{n} {}\n", "x".repeat(400)))
        .collect();
    let units: Vec<String> = (0..6).map(|n| format!("u{n}.service")).collect();
    let mut prints: Vec<(Look, &str)> = units
        .iter()
        .flat_map(|u| {
            [
                (Look::Unit(u), "ActiveState=failed\n"),
                (Look::Journal(u), noisy.as_str()),
            ]
        })
        .collect();
    prints.push((Look::Status, noisy.as_str()));
    let world = Looks::with(&prints);
    let stalls: Vec<Stall> = units
        .iter()
        .map(|u| {
            stall(
                "units",
                &format!("unit:{u}"),
                &format!("The unit {u} failed"),
            )
        })
        .collect();
    let said = gather(
        &world,
        &stalls.iter().collect::<Vec<_>>(),
        &Shown::new(),
        0.0,
    );
    assert!(said.len() <= SECTION_MAX, "{}", said.len());
    assert!(said.contains("more not shown"), "{said}");
    let one = gather(&world, &[&stalls[0]], &Shown::new(), 0.0);
    let part = &one
        [one.find("- units unit:u0.service").unwrap()..one.find("proj _host-view status").unwrap()];
    assert!(part.len() <= STALL_MAX, "{}", part.len());
    assert!(
        part.contains(TRUNCATED) && part.contains(&format!("{} x", LINES - 1)),
        "{part}"
    );
    let status = &one[one.find("proj _host-view status").unwrap()..];
    assert!(status.len() <= STATUS_MAX, "{}", status.len());
}

// A stall with nothing to look at (a crash, a PR) has no part of its own,
// though proj's status is still shown.
#[test]
fn only_units_and_proj_jobs_are_looked_at() {
    let world = Looks::with(&[(Look::Status, "pipeline: jobs\n")]);
    let st = stall("autoland", "sam/r#7", "PR #7 in sam/r");
    let crash = stall("units", "core:/bin/worker", "/bin/worker crashed");
    let said = gather(&world, &[&st, &crash], &BTreeMap::new(), 0.0);
    assert!(
        said.contains("proj _host-view status 10:\n    | pipeline: jobs\n"),
        "{said}"
    );
    assert!(
        !said.contains("sam/r#7") && !said.contains("worker"),
        "{said}"
    );
    assert_eq!(world.looked.borrow().clone(), ["proj _host-view status 10"]);
}

// Every look and stall title passes through the secret scrubber before any
// head or tail cut, so no token, credential or private key reaches the job's
// task even past a truncation edge.
#[test]
fn gather_scrubs_secrets_before_truncation_for_every_look_and_title() {
    let journal_val = "ghp_1234567890abcdefghij123456";
    let key_body = "SECRET_PRIVATE_KEY_MATERIAL_LINE";
    let state_val = "supersecret999";
    let log_val = "ghp_abcdef0123456789abcdef0123";
    let status_val = "ghp_9876543210fedcba9876543210";
    let unit_val = "xyzsecret12345678";
    let title_val = "sk-abcdefghijklmnopqrstuvwxyz123456";

    let mut journal = String::new();
    for i in 1..=25 {
        journal.push_str(&format!("12:{i:02} box foo[1]: padding line {i}\n"));
    }
    journal.push_str(&format!(
        "-----BEGIN RSA PRIVATE KEY-----\n{key_body}\n-----END RSA PRIVATE KEY-----\n\
         Authorization: Bearer {journal_val}\n"
    ));

    let unit_stall = stall(
        "units",
        "unit:foo.service",
        &format!("The unit foo.service failed token={title_val}"),
    );
    let proj_stall = stall("proj", "homelab-9", "proj job homelab-9");
    let world = Looks::with(&[
        (
            Look::Unit("foo.service"),
            &format!("cookie: session={unit_val}\n"),
        ),
        (Look::Journal("foo.service"), &journal),
        (
            Look::JobState("homelab-9"),
            &format!("https://user:{state_val}@example.com/repo\n"),
        ),
        (
            Look::JobLog("homelab-9"),
            &format!("password=\"{log_val}\"\n"),
        ),
        (
            Look::Status,
            &format!("Authorization: Bearer {status_val}\nhomelab-9 running\n"),
        ),
    ]);

    let said = gather(&world, &[&unit_stall, &proj_stall], &Shown::new(), 0.0);
    for (idx, needle) in [
        journal_val,
        key_body,
        state_val,
        log_val,
        status_val,
        unit_val,
        title_val,
    ]
    .iter()
    .enumerate()
    {
        assert!(
            !said.contains(needle),
            "unredacted fixture #{idx} leaked:\n{said}"
        );
    }
    assert!(said.contains("[redacted]"), "{said}");
    assert!(said.contains("[redacted private key]"), "{said}");
}
