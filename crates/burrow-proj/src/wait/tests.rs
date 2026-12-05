//! The closed wait type's own checks: what ends each variant, when each is
//! overdue, and how parks and awaits written before it read back.
use super::*;

const NOW: i64 = 10_000;

fn facts() -> Facts {
    Facts {
        now: NOW,
        stall: 60,
        await_for: 3600,
        ..Facts::default()
    }
}

fn q(id: &str, owner: bool) -> Question {
    Question {
        id: id.into(),
        owner,
    }
}

/// Each variant, a fact that ends it, and none: what isn't read never ends
/// a wait.
#[test]
fn each_wait_ends_on_its_own_fact_and_on_nothing_else() {
    let fp = |state: &str| format!(r#"{{"comments":0,"state":"{state}"}}"#);
    /// A wait, and what makes the fact that ends it so.
    type Case = (Wait, fn(&mut Facts));
    let cases: Vec<Case> = vec![
        (Wait::Slot(Kind::Drain), |f| {
            f.free.insert(Kind::Drain);
        }),
        (Wait::Job("o".into()), |f| {
            f.closed.insert("o".into());
        }),
        (Wait::Usage("claude".into(), NOW + 60), |f| {
            f.meters.insert("claude".into(), 0);
        }),
        (Wait::Quota(NOW - 1), |f| f.quota = Some(NOW - 1)),
        (Wait::Changed("sam/box#5".into(), fp("open")), |f| {
            f.seen.insert(
                "sam/box#5".into(),
                r#"{"comments":0,"state":"closed"}"#.into(),
            );
        }),
        (Wait::Answer(q("q1", false)), |f| {
            f.deadlines.insert("q1".into(), NOW);
        }),
        (Wait::Answer(q("q2", true)), |f| {
            f.answered.insert("q2".into());
        }),
        (Wait::Plan("sam/box#9".into()), |f| {
            f.landed.insert("sam/box#9".into());
        }),
        (Wait::Policy(Rule::Paused), |f| f.settings = Settings::Allow),
        (Wait::Login("claude".into()), |f| {
            f.logged_in.insert("claude".into());
        }),
    ];
    for (wait, end) in cases {
        let mut f = facts();
        // Quota and usage read their own time when no meter says: these
        // are still to come, so nothing yet ends them.
        if let Wait::Quota(_) = wait {
            f.quota = Some(NOW + 60);
        }
        assert!(!wait.ended(&f), "{wait:?} ended with nothing read");
        end(&mut f);
        assert!(wait.ended(&f), "{wait:?} didn't end on its fact");
    }
}

#[test]
fn what_doesnt_end_a_wait() {
    let f = facts();
    // A policy wait isn't ended by settings that weren't read, or that
    // deny it by another rule.
    assert!(!Wait::Policy(Rule::Allowed).ended(&f));
    let denied = Facts {
        settings: Settings::Deny(Rule::Level),
        ..facts()
    };
    assert!(!Wait::Policy(Rule::Allowed).ended(&denied));
    // A meter still holding outlasts the wait's own time.
    let mut held = facts();
    held.meters.insert("claude".into(), NOW + 60);
    assert!(!Wait::Usage("claude".into(), NOW - 1).ended(&held));
    // Read by its own time when no meter says.
    assert!(Wait::Usage("claude".into(), NOW).ended(&f));
    // A PR that looks as it was seen, or a baseline GitHub never gave.
    let mut seen = facts();
    seen.seen.insert("t".into(), r#"{"state":"open"}"#.into());
    assert!(!Wait::Changed("t".into(), r#"{"state":"open"}"#.into()).ended(&seen));
    assert!(!Wait::Changed("t".into(), String::new()).ended(&seen));
    // Only the owner's reply ends the owner's question: no deadline does.
    let mut late = facts();
    late.deadlines.insert("q".into(), NOW - 100);
    assert!(!Wait::Answer(q("q", true)).ended(&late));
    // An orphan ends on nothing at all.
    let mut all = facts();
    all.settings = Settings::Allow;
    all.free.extend([Kind::Inbox, Kind::Drain, Kind::Sorting]);
    assert!(!Wait::Orphan.ended(&all));
}

#[test]
fn every_wait_but_a_policy_is_overdue_some_time() {
    let mut f = facts();
    f.overdue.insert("o".into(), NOW + 5);
    f.overdue.insert("sam/box#9".into(), NOW + 6);
    f.deadlines.insert("q".into(), NOW + 7);
    let since = NOW - 100;
    for (wait, due) in [
        (Wait::Slot(Kind::Turn), Some(since + 60)),
        (Wait::Job("o".into()), Some(NOW + 5)),
        (Wait::Usage("claude".into(), NOW + 9), Some(NOW + 9)),
        (Wait::Quota(NOW + 8), Some(NOW + 8)),
        (Wait::Changed("t".into(), String::new()), Some(since + 3600)),
        (Wait::Answer(q("q", false)), Some(NOW + 7)),
        (Wait::Plan("sam/box#9".into()), Some(NOW + 6)),
        (Wait::Login("claude".into()), Some(since + 60)),
        (Wait::Orphan, Some(since)),
        // A person's pause is shown as one, never as a stall.
        (Wait::Policy(Rule::Paused), None),
    ] {
        assert_eq!(wait.overdue_at(since, &f), due, "{wait:?}");
    }
}

/// A park from before waits were typed reads back by the words it kept;
/// one that names none is an orphan, never a wait on nothing in particular.
#[test]
fn a_park_from_before_the_type_reads_back_by_its_words() {
    for (words, wait) in [
        (Some(DENIED), Wait::Policy(Rule::Allowed)),
        (Some("the inbox pass"), Wait::Slot(Kind::Inbox)),
        (Some("a drain slot"), Wait::Slot(Kind::Drain)),
        (Some("a sorting slot"), Wait::Slot(Kind::Sorting)),
        (Some("something else"), Wait::Orphan),
        (None, Wait::Orphan),
    ] {
        assert_eq!(Wait::said(words), wait, "{words:?}");
        if wait != Wait::Orphan {
            assert_eq!(wait.says(), words.unwrap());
        }
    }
    // Typed parks keep the words an older proj reads beside the wait.
    let park = crate::policy::Park::new("done", "1", false, 7, Wait::Slot(Kind::Drain));
    let json: serde_json::Value = serde_json::to_value(&park).unwrap();
    assert_eq!(json["wait"], "a drain slot");
    let back: crate::policy::Park = serde_json::from_value(json).unwrap();
    assert_eq!(back.wait(), Wait::Slot(Kind::Drain));
    let legacy: crate::policy::Park =
        serde_json::from_str(r#"{"state":"done","turn":"1","first":false,"at":1}"#).unwrap();
    assert_eq!(legacy.wait(), Wait::Orphan);
}

/// An await line is a wait written out: each one an await can hold reads
/// back as itself.
#[test]
fn an_await_line_reads_back_as_its_wait() {
    for wait in [
        Wait::Changed("sam/box#5".into(), r#"{"state":"open"}"#.into()),
        Wait::Quota(NOW),
        Wait::Usage("claude".into(), NOW),
        Wait::Job("o".into()),
        Wait::Plan("sam/box#9".into()),
    ] {
        let line = wait.await_line(5).unwrap();
        let a = crate::job::awaits(&line).pop().unwrap();
        assert_eq!(a.since, "5");
        assert_eq!(Wait::awaited(&a, "claude"), wait);
    }
    for wait in [
        Wait::Slot(Kind::Turn),
        Wait::Policy(Rule::Paused),
        Wait::Answer(q("q", false)),
        Wait::Login("claude".into()),
        Wait::Orphan,
    ] {
        assert_eq!(wait.await_line(5), None, "{wait:?}");
    }
}

/// The lines `proj lifecycle` prints are a contract (burrow-process reads
/// `ask`, `owner` and `await TARGET`): each wait a turn holds prints one.
#[test]
fn each_held_wait_prints_a_lifecycle_line() {
    for (wait, line) in [
        (Wait::Slot(Kind::Transfer), Some("retry")),
        (Wait::Answer(q("q", false)), Some("ask")),
        (Wait::Answer(q("q", true)), Some("owner")),
        (
            Wait::Changed("sam/r#5".into(), String::new()),
            Some("await sam/r#5"),
        ),
        (Wait::Quota(7), Some("quota GitHub 7")),
        (Wait::Usage("claude".into(), 7), Some("usage claude 7")),
        (Wait::Slot(Kind::Turn), None),
        (Wait::Policy(Rule::Allowed), None),
        (Wait::Orphan, None),
    ] {
        assert_eq!(wait.line().as_deref(), line, "{wait:?}");
        assert_eq!(wait.held(), line.is_some(), "{wait:?}");
    }
}
