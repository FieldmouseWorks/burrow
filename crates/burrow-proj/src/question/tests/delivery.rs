//! `notify` against a notifier that answers as burrow-notify does
//! (crates/burrow-health/src/notify.rs and its bin): `ensure` and `close`
//! exit 0 whatever GitHub or runuser did (2 on a usage error), and `pending`
//! exits 0 while the notice's stamp is kept, 1 once it isn't. Nothing it
//! says confirms that an open reached its issue, so an open notice asks for
//! another pass however its `ensure` went; a close stops asking only once
//! `pending` exits 1.

use super::*;

/// burrow-notify as it answers, with GitHub and runuser stood in for by
/// flags in the fixture's folder:
/// - `no-runuser`: runuser couldn't make it the notifier's user;
/// - `github-down`: listing or labelling the issues fails, before any stamp,
///   and a close leaves its stamp;
/// - `create-fails`: the issue isn't made, after its stamp was kept;
/// - `update-fails`: an issue that no longer says the notice isn't changed;
/// - `usage-error`: every word exits 2; `pending-error`: `pending` does.
///
/// Its looks are hermetic: no host systemd, inbox or watchdog.
fn notifier(f: &mut Fixture) {
    let script = f.dir.path().join("burrow-notify");
    burrow_test::executable(
        &script,
        format!(
            r#"#!/bin/sh
cd '{}'
printf '%s %s\n' "$1" "$2" >> calls
test -f usage-error && exit 2
if test "$1" = pending; then
  test -f pending-error && exit 2
  test -f "stamp-$2"
  exit
fi
test -f no-runuser && exit 0
case "$1" in
ensure)
  test -f github-down && exit 0
  printf '%s' "$4" > want
  if test -f "issue-$2"; then
    cmp -s want "issue-$2" && exit 0
    test -f update-fails && exit 0
    mv want "issue-$2"
    exit 0
  fi
  touch "stamp-$2"
  test -f create-fails && exit 0
  mv want "issue-$2"
  printf '%s\n' "$4" >> deliveries ;;
close)
  test -f "stamp-$2" || exit 0
  test -f github-down && exit 0
  rm -f "issue-$2" "stamp-$2" ;;
esac
"#,
            f.dir.path().display()
        ),
    );
    f.cfg.notify = Some(script);
    f.cfg.wake = f.dir.path().join("wake.json");
    f.cfg.waits = None;
    f.cfg.inbox = None;
    f.cfg.kick.clear();
    let control = f.dir.path().join("systemctl");
    burrow_test::executable(
        &control,
        "#!/bin/sh\ncase \"$*\" in *is-active*) exit 3 ;; *LoadState*) echo not-found ;; *ActiveState*) echo inactive ;; esac\n",
    );
    f.cfg.tools.systemctl = control;
    f.cfg.tools.systemd_run = "true".into();
}

/// Whether a watcher's look books another look at every repo: a retry.
fn retry_booked(f: &Fixture) -> bool {
    crate::watch::look(&f.cfg, "").unwrap();
    let booked: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&f.cfg.wake).unwrap()).unwrap();
    booked.get("").is_some()
}

/// Where the notifier keeps `key`'s stamp, and the issue GitHub has for it.
fn kept(f: &Fixture, key: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    (
        f.dir.path().join(format!("stamp-{key}")),
        f.dir.path().join(format!("issue-{key}")),
    )
}

#[test]
fn an_open_notice_asks_for_another_pass_however_its_ensure_went() {
    let mut f = Fixture::new();
    notifier(&mut f);
    f.ending(1, "ask");
    let (stamp, issue) = kept(&f, &notice_key("j1", "1"));

    // Each way ensure fails while it still exits 0: before its stamp (as
    // runuser, or listing and labelling the issues) and after it (making
    // the issue). `pending` then answers 1 for the first two, 0 for the last:
    // neither is delivery.
    for (flag, stamped) in [
        ("no-runuser", false),
        ("github-down", false),
        ("create-fails", true),
    ] {
        f.flag(flag);
        assert!(notify(&f.cfg, &f.job()).unwrap(), "{flag}: no retry asked");
        assert_eq!(stamp.exists(), stamped, "{flag}");
        assert!(!issue.exists(), "{flag}");
        assert!(retry_booked(&f), "{flag}: no retry booked");
        f.clear(flag);
    }
    // An ensure that exits nonzero, and a notifier that can't be run.
    f.flag("usage-error");
    assert!(notify(&f.cfg, &f.job()).is_err());
    assert!(retry_booked(&f), "usage error: no retry booked");
    f.clear("usage-error");
    let saved = f.cfg.notify.replace(f.dir.path().join("missing"));
    assert!(notify(&f.cfg, &f.job()).is_err());
    assert!(retry_booked(&f), "spawn failure: no retry booked");
    f.cfg.notify = saved;

    // Delivered: still replayed, idempotently, as nothing confirms it.
    assert!(
        notify(&f.cfg, &f.job()).unwrap(),
        "delivered: no retry asked"
    );
    assert!(stamp.exists() && issue.exists());
    assert!(retry_booked(&f), "delivered: no retry booked");
    assert_eq!(f.deliveries().matches("needs your answer").count(), 1);

    // An issue that no longer says the notice, whose update fails, and the
    // pass after that changes it back.
    fs::write(&issue, "stale").unwrap();
    f.flag("update-fails");
    assert!(notify(&f.cfg, &f.job()).unwrap(), "failed update: no retry");
    assert_eq!(fs::read_to_string(&issue).unwrap(), "stale");
    assert!(retry_booked(&f), "failed update: no retry booked");
    f.clear("update-fails");
    assert!(notify(&f.cfg, &f.job()).unwrap());
    assert!(
        fs::read_to_string(&issue)
            .unwrap()
            .contains("needs your answer")
    );
}

#[test]
fn a_close_asks_again_until_pending_says_its_notice_is_gone() {
    let mut f = Fixture::new();
    notifier(&mut f);
    f.ending(1, "ask");
    let key = notice_key("j1", "1");
    let (stamp, issue) = kept(&f, &key);
    assert!(notify(&f.cfg, &f.job()).unwrap());
    assert!(stamp.exists() && issue.exists());
    f.ending(2, "done");
    let closed = f.job().turn("1", "question-closed");

    // Closes that exit 0 but leave the notice kept: `pending` answers 0.
    for flag in ["github-down", "no-runuser"] {
        f.flag(flag);
        assert!(notify(&f.cfg, &f.job()).unwrap(), "{flag}: no retry asked");
        assert!(stamp.exists() && issue.exists(), "{flag}");
        assert!(!closed.exists(), "{flag}: taken for closed");
        assert!(retry_booked(&f), "{flag}: no retry booked");
        f.clear(flag);
    }
    // A close that exits nonzero, and one that can't be run.
    f.flag("usage-error");
    assert!(notify(&f.cfg, &f.job()).is_err());
    assert!(!closed.exists());
    f.clear("usage-error");
    let saved = f.cfg.notify.replace(f.dir.path().join("missing"));
    assert!(notify(&f.cfg, &f.job()).is_err());
    assert!(!closed.exists());
    f.cfg.notify = saved;
    // Closed, but `pending` can't say so.
    f.flag("pending-error");
    assert!(notify(&f.cfg, &f.job()).unwrap(), "unconfirmed: no retry");
    assert!(!stamp.exists() && !issue.exists());
    assert!(!closed.exists(), "taken for closed without pending's 1");
    f.clear("pending-error");

    // `pending` says it's gone: closed, and nothing more is asked.
    assert!(
        !notify(&f.cfg, &f.job()).unwrap(),
        "confirmed close retried"
    );
    assert!(closed.exists());
    assert!(!retry_booked(&f), "confirmed close booked a retry");
    let calls = fs::read_to_string(f.dir.path().join("calls")).unwrap();
    assert!(!notify(&f.cfg, &f.job()).unwrap());
    assert_eq!(
        fs::read_to_string(f.dir.path().join("calls")).unwrap(),
        calls,
        "a closed notice asked the notifier again"
    );
}

#[test]
fn a_followers_hidden_notice_asks_again_until_pending_says_it_is_gone() {
    let mut f = Fixture::new();
    notifier(&mut f);
    let setup = |id: &str| {
        let job = Job::new(&f.cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        crate::policy::bind(
            &job,
            crate::policy::Identity::Local,
            crate::policy::Kind::Manual,
        )
        .unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.turn("1", "end"), "ask\n").unwrap();
        fs::write(job.turn("1", "outcome"), "done\n").unwrap();
        job.mark_ended();
        fs::write(
            job.turn("1", "jsonl"),
            format!(
                "{{\"type\":\"result\",\"result\":\"Question for {id}?\",\"is_error\":false}}\n"
            ),
        )
        .unwrap();
        crate::ask::record(
            &job,
            &crate::ask::Recommendation {
                default: "leave it".into(),
                one_way: false,
                about: None,
            },
        )
        .unwrap();
        crate::ask::finish(&f.cfg, &job, "ask").unwrap();
    };
    setup("leader");
    setup("follower");
    let leader = crate::ask::merge(
        &f.cfg,
        "shared-question",
        &["leader".into(), "follower".into()],
    )
    .unwrap();
    let follower = Job::new(
        &f.cfg,
        if leader == "leader" {
            "follower"
        } else {
            "leader"
        },
    );
    assert_eq!(
        crate::ask::follows(&follower).unwrap().as_deref(),
        Some(leader.as_str())
    );
    // Its own notice went out before the merge.
    let (stamp, issue) = kept(&f, &notice_key(follower.id, "1"));
    fs::write(&stamp, "1\n").unwrap();
    fs::write(&issue, "its own question").unwrap();
    let hidden = follower.turn("1", "question-hidden");
    let hid = || read(&hidden).as_deref() == Some("closed");

    f.flag("github-down");
    assert!(notify(&f.cfg, &follower).unwrap(), "kept: no retry asked");
    assert!(stamp.exists() && !hid());
    f.clear("github-down");
    f.flag("usage-error");
    assert!(notify(&f.cfg, &follower).is_err());
    assert!(!hid());
    f.clear("usage-error");
    f.flag("pending-error");
    assert!(notify(&f.cfg, &follower).unwrap(), "unconfirmed: no retry");
    assert!(!stamp.exists() && !issue.exists());
    assert!(!hid(), "hidden without pending's 1");
    f.clear("pending-error");

    assert!(
        !notify(&f.cfg, &follower).unwrap(),
        "confirmed hide retried"
    );
    assert!(hid());
}
