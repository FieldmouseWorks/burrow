use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::machine::{Machine, ok, queued, said};

fn with_busy_unit(m: &Machine, unit: &str) {
    let path = m.path("config.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["busyUnits"] = serde_json::json!([unit]);
    fs::write(path, config.to_string()).unwrap();
}

#[test]
fn a_trial_reboots_once_into_its_menu_entry() {
    let m = queued();
    let out = m.run(&["trial"]);
    assert_eq!(said(&out), ok(""));
    assert_eq!(m.state("boot-trying"), Some(format!("{}\n", m.sys("two"))));
    let title = "NixOS - All configurations>NixOS - two";
    let (boot, fallback) = (
        m.path("boot/grub/grubenv.tmp"),
        m.path("boot-fallback/grub/grubenv.tmp"),
    );
    // Each grubenv made first, and none where there's no GRUB.
    assert_eq!(
        m.fake("grub-editenv"),
        format!(
            "{b} create\n{b} set next_entry={title}\n{f} create\n{f} set next_entry={title}\n",
            b = boot.display(),
            f = fallback.display()
        )
    );
    assert!(m.path("boot/grub/grubenv").exists());
    assert!(m.path("boot-fallback/grub/grubenv").exists());
    assert!(!boot.exists());
    assert!(!fallback.exists());
    assert_eq!(
        m.fake("journal"),
        format!("-t box-boot -p warning rebooting once into: {title}\n")
    );
    let systemctl = m.fake("systemctl");
    assert!(systemctl.ends_with("\nreboot\n"), "{systemctl}");
    // The box was idle: with no busy units or runners configured, no list-units call is made.
    assert!(!systemctl.contains("list-units"), "{systemctl}");
    // The trial stays queued until the boot after settles it; a second trial
    // in the same boot leaves grubenv alone, and after a reboot an existing
    // grubenv is used as it is.
    assert!(m.state("boot-trial").is_some());
    assert_eq!(said(&m.run(&["trial"])), ok("reboot already underway\n"));
    assert_eq!(m.fake("grub-editenv"), "");
    assert_eq!(m.fake("systemctl"), "");
    m.boots("one");
    assert_eq!(said(&m.run(&["trial"])), ok(""));
    assert_eq!(
        m.fake("grub-editenv"),
        format!(
            "{b} set next_entry={title}\n{f} set next_entry={title}\n",
            b = boot.display(),
            f = fallback.display()
        )
    );
}

#[test]
fn nothing_queued_or_proven_since_is_no_reboot() {
    let m = Machine::new();
    assert_eq!(said(&m.run(&["trial", "--force"])), ok("no trial queued\n"));
    let m = queued();
    // A trial of what came up since (the kernel booted by hand, say).
    fs::write(m.path("state/boot-proven"), format!("{}\n", m.bits("two"))).unwrap();
    let out = m.run(&["trial"]);
    assert_eq!(
        said(&out),
        ok(&format!(
            "already proven; {} is the boot default\n",
            m.sys("two")
        ))
    );
    assert_eq!(m.fake("switch-to-configuration"), "two boot\n");
    assert_eq!(m.state("boot-default"), Some(format!("{}\n", m.sys("two"))));
    assert_eq!(m.state("boot-trial"), None);
    assert_eq!(m.fake("systemctl"), "");
}

#[test]
fn busy_units_put_a_trial_off_until_the_deadline_or_forced() {
    let postponed = ok("work running; trial postponed\n");
    let m = queued();
    with_busy_unit(&m, "box-backup.service");
    m.set("backup", "box-backup.service loaded activating start x\n");
    for words in [&["trial"][..], &["trial", "--deadline"]] {
        assert_eq!(said(&m.run(words)), postponed, "{words:?}");
    }
    assert!(!m.fake("systemctl").contains("reboot"));
    assert_eq!(m.state("boot-trying"), None);
    // Forced, it goes.
    assert_eq!(said(&m.run(&["trial", "--force"])), ok(""));
    assert!(m.fake("systemctl").ends_with("reboot\n"));

    // Queued two days ago, the daily timer's start goes whatever's running;
    // one an event started still waits, at any hour.
    let m = queued();
    with_busy_unit(&m, "box-backup.service");
    m.set("backup", "box-backup.service loaded activating start x\n");
    let set_since_ago = |secs| {
        let epoch = burrow_process::stamp().as_secs() - secs;
        fs::write(m.path("state/boot-trial-since"), format!("{epoch}\n")).unwrap();
    };
    set_since_ago(2 * 24 * 3600 - 60);
    assert_eq!(said(&m.run(&["trial", "--deadline"])), postponed);
    set_since_ago(2 * 24 * 3600 + 1);
    assert_eq!(said(&m.run(&["trial"])), postponed);
    assert!(!m.fake("systemctl").contains("reboot"));
    assert_eq!(m.state("boot-trying"), None);
    assert_eq!(said(&m.run(&["trial", "--deadline"])), ok(""));
    assert!(m.fake("systemctl").ends_with("reboot\n"));
}

#[test]
fn subsequent_deploys_do_not_reset_the_trial_deadline() {
    let postponed = ok("work running; trial postponed\n");
    let m = queued();
    with_busy_unit(&m, "box-backup.service");
    m.set("backup", "box-backup.service loaded activating start x\n");
    let ago_secs = 2 * 24 * 3600 + 60;
    let ago = SystemTime::now() - Duration::from_secs(ago_secs);
    // Backdate whichever timestamp file records the initial queue time.
    let trial = File::options()
        .write(true)
        .open(m.path("state/boot-trial"))
        .unwrap();
    trial.set_modified(ago).unwrap();
    let since_path = m.path("state/boot-trial-since");
    if since_path.exists() {
        let epoch = ago.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        fs::write(&since_path, format!("{epoch}\n")).unwrap();
    }
    let before_since = m.state("boot-trial-since");
    // A subsequent daily deploy queues a newer generation with an unproven kernel.
    m.system("three", "k2", "i1", "quiet loglevel=5");
    m.menu(&["one", "two", "three"]);
    assert_eq!(m.run(&["default", &m.sys("three")]).status.code(), Some(0));
    assert_eq!(m.state("boot-trial"), Some(format!("{}\n", m.sys("three"))));
    assert_eq!(m.state("boot-trial-since"), before_since);
    assert!(before_since.is_some(), "boot-trial-since must be recorded");
    // Event-driven trial still waits, but --deadline must honor the original queue time.
    assert_eq!(said(&m.run(&["trial"])), postponed);
    assert!(!m.fake("systemctl").contains("reboot"));
    assert_eq!(said(&m.run(&["trial", "--deadline"])), ok(""));
    assert!(m.fake("systemctl").ends_with("reboot\n"));
    assert_eq!(
        m.state("boot-trying"),
        Some(format!("{}\n", m.sys("three")))
    );
    // Unqueueing (e.g. a proven default) removes boot-trial-since, so a later
    // new trial gets a fresh 2-day clock.
    m.boots("one");
    assert_eq!(m.run(&["default", &m.sys("one")]).status.code(), Some(0));
    assert_eq!(m.state("boot-trial"), None);
    assert_eq!(m.state("boot-trial-since"), None);
    m.system("four", "k4", "i1", "quiet");
    m.menu(&["one", "four"]);
    assert_eq!(m.run(&["default", &m.sys("four")]).status.code(), Some(0));
    assert!(m.state("boot-trial-since").is_some());
    assert_eq!(said(&m.run(&["trial", "--deadline"])), postponed);
    assert!(!m.fake("systemctl").contains("reboot"));
}

#[test]
fn pre_upgrade_queued_trial_keeps_its_mtime_across_redeploy() {
    let m = queued();
    with_busy_unit(&m, "box-backup.service");
    m.set("backup", "box-backup.service loaded activating start x\n");
    let _ = fs::remove_file(m.path("state/boot-trial-since"));
    let ago = SystemTime::now() - Duration::from_secs(2 * 24 * 3600 + 60);
    let trial = File::options()
        .write(true)
        .open(m.path("state/boot-trial"))
        .unwrap();
    trial.set_modified(ago).unwrap();
    // Redeploying after upgrading must carry the existing boot-trial mtime into
    // boot-trial-since before overwriting boot-trial.
    m.system("three", "k2", "i1", "quiet loglevel=5");
    m.menu(&["one", "two", "three"]);
    assert_eq!(m.run(&["default", &m.sys("three")]).status.code(), Some(0));
    assert!(m.state("boot-trial-since").is_some());
    assert_eq!(said(&m.run(&["trial", "--deadline"])), ok(""));
    assert!(m.fake("systemctl").ends_with("reboot\n"));
}

#[test]
fn a_kernel_that_failed_is_unqueued_never_trialled() {
    // A trial that failed, whose check couldn't unqueue it.
    for words in [
        &["trial"][..],
        &["trial", "--deadline"],
        &["trial", "--force"],
    ] {
        let m = queued();
        fs::write(m.path("state/boot-failed"), format!("{}\n", m.bits("two"))).unwrap();
        let out = m.run(words);
        assert_eq!(
            said(&out),
            (
                Some(0),
                String::new(),
                format!(
                    "{}'s kernel failed to boot before; its trial is unqueued\n",
                    m.sys("two")
                )
            ),
            "{words:?}"
        );
        assert_eq!(m.state("boot-trial"), None, "{words:?}");
        assert_eq!(m.state("boot-trying"), None, "{words:?}");
        assert_eq!(m.fake("grub-editenv"), "", "{words:?}");
        assert!(!m.fake("systemctl").contains("reboot"), "{words:?}");
        // Nothing left to try.
        assert_eq!(said(&m.run(words)), ok("no trial queued\n"), "{words:?}");
    }
}

#[test]
fn a_pending_switch_puts_a_trial_off_even_forced() {
    let m = queued();
    fs::write(m.path("switch/pending"), "").unwrap();
    for words in [&["trial"][..], &["trial", "--force"]] {
        assert_eq!(
            said(&m.run(words)),
            ok("a switch is pending; trial postponed\n")
        );
    }
    assert!(!m.fake("systemctl").contains("reboot"));
    assert_eq!(m.fake("grub-editenv"), "");
}

#[test]
fn a_trial_not_in_the_menu_or_that_cant_be_set_reboots_nothing() {
    let m = queued();
    m.menu(&["one"]);
    let out = m.run(&["trial"]);
    assert_eq!(
        said(&out),
        (
            Some(1),
            String::new(),
            format!("box-boot: {} is not in the GRUB menu\n", m.sys("two"))
        )
    );
    assert_eq!(m.state("boot-trying"), None);
    assert!(!m.fake("systemctl").contains("reboot"));
    // grubenv refusing it: the boot after this one isn't a trial.
    m.menu(&["one", "two"]);
    m.set("fail-editenv-set", "");
    let out = m.run(&["trial"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        said(&out)
            .2
            .contains("set next_entry=NixOS - All configurations>NixOS - two: exit status: 1")
    );
    assert_eq!(m.state("boot-trying"), None);
    let editenv = m.fake("grub-editenv");
    for grub in ["boot", "boot-fallback"] {
        let env = m.path(grub).join("grub/grubenv.tmp");
        assert!(
            editenv.contains(&format!("{} unset next_entry\n", env.display())),
            "{editenv}"
        );
    }
    assert!(!m.fake("systemctl").contains("reboot"));
    // A reboot that fails says so.
    fs::remove_file(m.path("fake/fail-editenv-set")).unwrap();
    m.set("fail-reboot", "");
    let out = m.run(&["trial"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(said(&out).2.ends_with("systemctl reboot: exit status: 1\n"));
}

#[test]
fn a_trial_a_grubenv_wont_let_go_of_is_still_checked_as_one() {
    let m = queued();
    let (boot, fallback) = (
        m.path("boot/grub/grubenv.tmp"),
        m.path("boot-fallback/grub/grubenv.tmp"),
    );
    let unset = |env: &Path| format!("{} unset next_entry\n", env.display());
    // Set in /boot, refused in /boot-fallback: taken back from both.
    m.set("fail-editenv-set-boot-fallback", "");
    let out = m.run(&["trial"]);
    let (code, _, stderr) = said(&out);
    assert_eq!(code, Some(1));
    assert!(
        stderr.contains(&format!("{} set next_entry=", fallback.display())),
        "{stderr}"
    );
    let editenv = m.fake("grub-editenv");
    assert!(editenv.contains(&unset(&boot)), "{editenv}");
    assert!(editenv.contains(&unset(&fallback)), "{editenv}");
    assert_eq!(m.state("boot-trying"), None);
    // /boot won't let it go either. The take-back still reaches
    // /boot-fallback, and as the boot after may be the trial, it's still
    // tracked as one.
    m.set("fail-editenv-unset-boot", "");
    let out = m.run(&["trial"]);
    let (code, _, stderr) = said(&out);
    assert_eq!(code, Some(1));
    // What it couldn't take back, after what it couldn't set.
    let back = stderr.split_once("; taking it back: ").map(|(_, b)| b);
    assert!(
        back.is_some_and(|b| b.ends_with(&format!(
            "{} unset next_entry: exit status: 1\n",
            boot.display()
        ))),
        "{stderr}"
    );
    assert!(m.fake("grub-editenv").contains(&unset(&fallback)));
    assert_eq!(m.state("boot-trying"), Some(format!("{}\n", m.sys("two"))));
    assert!(!m.fake("systemctl").contains("reboot"));
    // GRUB boots it, without sshd: checked as the trial it is.
    fs::remove_file(m.path("fake/fail-editenv-unset-boot")).unwrap();
    m.boots("two");
    m.set("sshd-down", "");
    assert_eq!(said(&m.run(&["check"])), ok(""));
    assert_eq!(m.state("boot-failed"), Some(m.bits("two")));
    assert!(
        m.fake("systemctl")
            .ends_with("-q is-active sshd.service\nreboot\n")
    );
    assert_eq!(m.state("boot-trying"), None);
}

#[test]
fn a_later_trial_waits_while_a_grubenv_may_boot_an_older_one() {
    let m = queued();
    let (boot, fallback) = (
        m.path("boot/grub/grubenv.tmp"),
        m.path("boot-fallback/grub/grubenv.tmp"),
    );
    m.run(&["trial"]);
    // Two didn't come up (watchdog reset back to one), and /boot-fallback won't let it go.
    m.boots("one");
    m.set("fail-editenv-unset-boot-fallback", "");
    m.run(&["check"]);
    assert_eq!(m.state("boot-failed"), Some(m.bits("two")));
    // Three queued since, which /boot-fallback won't take either.
    m.system("three", "k3", "i1", "quiet");
    m.menu(&["one", "two", "three"]);
    let (two, three) = (m.sys("two"), m.sys("three"));
    m.run(&["default", &three]);
    m.set("fail-editenv-set-boot-fallback", "");
    for f in ["grub-editenv", "systemctl"] {
        m.fake(f);
    }
    // However often it's tried, forced or not, three waits, and two is the
    // trial still tracked.
    for words in [&["trial"][..], &["trial", "--force"], &["trial"]] {
        let (code, stdout, stderr) = said(&m.run(words));
        assert_eq!((code, stdout.as_str()), (Some(1), ""), "{words:?}");
        assert!(
            stderr.starts_with(&format!(
                "box-boot: a grubenv may still boot the trial of {two}, so {three} waits: "
            )),
            "{stderr}"
        );
        assert!(
            stderr.ends_with(&format!(
                "{} unset next_entry: exit status: 1\n",
                fallback.display()
            )),
            "{stderr}"
        );
        assert_eq!(m.state("boot-trying"), Some(format!("{two}\n")));
        let editenv = m.fake("grub-editenv");
        assert!(!editenv.contains(" set "), "{editenv}");
        assert!(!m.fake("systemctl").contains("reboot"));
    }
    assert_eq!(m.state("boot-trial"), Some(format!("{three}\n")));
    // Booted from /boot-fallback's disk, two is rebooted out of as the
    // failed trial it is, never proven; and three isn't taken for failed.
    m.boots("two");
    assert_eq!(said(&m.run(&["check"])).0, Some(1));
    assert!(m.fake("systemctl").ends_with("reboot\n"));
    assert!(!m.state("boot-proven").unwrap().contains(&m.bits("two")));
    assert_eq!(m.state("boot-failed"), Some(m.bits("two")));
    assert_eq!(m.state("boot-trial"), Some(format!("{three}\n")));
    // Once /boot-fallback lets go, three's trial takes its place.
    for f in [
        "fail-editenv-unset-boot-fallback",
        "fail-editenv-set-boot-fallback",
    ] {
        fs::remove_file(m.path("fake").join(f)).unwrap();
    }
    m.boots("one");
    m.fake("grub-editenv");
    assert_eq!(said(&m.run(&["trial"])), ok(""));
    let title = "NixOS - All configurations>NixOS - three";
    assert_eq!(
        m.fake("grub-editenv"),
        format!(
            "{b} unset next_entry\n{f} unset next_entry\n{b} set next_entry={title}\n{f} set next_entry={title}\n",
            b = boot.display(),
            f = fallback.display()
        )
    );
    assert_eq!(m.state("boot-trying"), Some(format!("{three}\n")));
    assert!(m.fake("systemctl").ends_with("reboot\n"));
}

#[test]
fn an_older_trial_that_never_booted_makes_way_once_let_go_of() {
    let m = queued();
    // Two's trial couldn't be set in /boot-fallback, nor taken back from
    // /boot: no reboot, and still tracked.
    m.set("fail-editenv-set-boot-fallback", "");
    m.set("fail-editenv-unset-boot", "");
    assert_eq!(said(&m.run(&["trial"])).0, Some(1));
    assert_eq!(m.state("boot-trying"), Some(format!("{}\n", m.sys("two"))));
    // Three queued since: while /boot keeps two, it waits.
    m.system("three", "k3", "i1", "quiet");
    m.menu(&["one", "two", "three"]);
    m.run(&["default", &m.sys("three")]);
    assert_eq!(said(&m.run(&["trial"])).0, Some(1));
    assert_eq!(m.state("boot-trying"), Some(format!("{}\n", m.sys("two"))));
    // Once /boot lets go, three goes, and two is neither proven nor failed.
    for f in ["fail-editenv-set-boot-fallback", "fail-editenv-unset-boot"] {
        fs::remove_file(m.path("fake").join(f)).unwrap();
    }
    m.fake("systemctl");
    assert_eq!(said(&m.run(&["trial"])), ok(""));
    assert_eq!(
        m.state("boot-trying"),
        Some(format!("{}\n", m.sys("three")))
    );
    assert!(m.fake("systemctl").ends_with("reboot\n"));
    assert_eq!(m.state("boot-failed"), Some(String::new()));
    assert_eq!(m.state("boot-proven"), Some(String::new()));
}

#[test]
fn update_and_runner_work_postpone_until_the_completion_retry() {
    for (field, pattern, fake, unit) in [
        (
            "busyUnits",
            "box-update.service",
            "update",
            "box-update.service loaded activating start x\n",
        ),
        (
            "busyUnits",
            "box-backup.service",
            "backup",
            "box-backup.service loaded activating start x\n",
        ),
        (
            "runners",
            "ci-runner.service",
            "runners",
            "ci-runner.service loaded active running x\n",
        ),
    ] {
        let m = queued();
        let path = m.path("config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config[field] = serde_json::json!([pattern]);
        std::fs::write(path, config.to_string()).unwrap();
        m.set(fake, unit);
        assert_eq!(
            said(&m.run(&["trial"])),
            ok("work running; trial postponed\n")
        );
        assert!(!m.fake("systemctl").contains("reboot"));
        // The event retries the same command after the work leaves.
        m.set(fake, "");
        assert_eq!(said(&m.run(&["trial"])), ok(""));
        assert!(m.fake("systemctl").ends_with("reboot\n"));
    }
}

#[test]
fn a_completion_event_requests_another_trial_attempt() {
    let m = queued();
    with_busy_unit(&m, "box-backup.service");
    m.set(
        "events",
        r#"{"MESSAGE_ID":"9d1aaa27d60140bd96365438aad20286","UNIT":"box-backup.service","_SYSTEMD_UNIT":"init.scope"}
"#,
    );
    let out = m.run(&["watch"]);
    // Losing the journal stream fails the watcher so systemd restarts it.
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        m.fake("systemctl")
            .matches("start --no-block box-boot-trial.service")
            .count(),
        2
    );
}

#[test]
fn what_a_postponed_trial_logs_requests_no_other_attempt() {
    let m = queued();
    // The transient unit and session a trial's `systemctl --user -M` starts.
    m.set(
        "events",
        r#"{"MESSAGE_ID":"39f53479d3a045ac8e11786248231fbf","UNIT":"run-p675876-i63576323.service","_SYSTEMD_UNIT":"init.scope"}
{"MESSAGE_ID":"39f53479d3a045ac8e11786248231fbf","UNIT":"session-4542.scope","_SYSTEMD_UNIT":"init.scope"}
{"MESSAGE_ID":"7ad2d189f7e94e70a38c781354912448","UNIT":"run-p675876-i63576323.service","_SYSTEMD_UNIT":"init.scope"}
"#,
    );
    let out = m.run(&["watch"]);
    assert_eq!(out.status.code(), Some(1));
    // Only the attempt it makes on starting.
    assert_eq!(
        m.fake("systemctl")
            .matches("start --no-block box-boot-trial.service")
            .count(),
        1
    );
}

#[test]
fn concurrent_trials_only_reboot_and_edit_grubenv_once() {
    let m = queued();
    m.set(
        "reboot-hook",
        "touch \"$FAKE/in-reboot\"\nwhile [ ! -e \"$FAKE/release-reboot\" ]; do sleep 0.01; done\n",
    );
    let mut first = m.spawn(&["trial"]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !m.path("fake/in-reboot").exists() {
        if first.try_wait().unwrap().is_some() {
            panic!(
                "first trial exited before reboot: {:?}",
                said(&first.wait_with_output().unwrap())
            );
        }
        assert!(
            Instant::now() < deadline,
            "first trial never reached reboot"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut second = m.spawn(&["trial", "--force"]);
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        second.try_wait().unwrap().is_none(),
        "second trial did not wait on boot-lock"
    );
    m.set("release-reboot", "");
    assert_eq!(said(&first.wait_with_output().unwrap()), ok(""));
    assert_eq!(
        said(&second.wait_with_output().unwrap()),
        ok("reboot already underway\n")
    );
    let editenv = m.fake("grub-editenv");
    assert_eq!(editenv.matches(" set next_entry=").count(), 2, "{editenv}");
    let systemctl = m.fake("systemctl");
    assert_eq!(
        systemctl.lines().filter(|&l| l == "reboot").count(),
        1,
        "{systemctl}"
    );
}

#[test]
fn a_failed_reboot_clears_the_sentinel_while_a_killed_one_keeps_it() {
    let m = queued();
    // Synchronous failure clears the sentinel so a retry can proceed.
    m.set("fail-reboot", "");
    assert_eq!(said(&m.run(&["trial"])).0, Some(1));
    assert!(!m.path("run/box-boot/rebooting").exists());
    fs::remove_file(m.path("fake/fail-reboot")).unwrap();
    m.fake("grub-editenv");
    m.fake("systemctl");
    // Killed by a signal (e.g. SIGTERM during shutdown) keeps the sentinel
    // so a concurrent trial never re-edits grubenv.
    m.set("signal-reboot", "");
    assert_eq!(said(&m.run(&["trial"])).0, Some(1));
    assert!(m.path("run/box-boot/rebooting").exists());
    m.fake("grub-editenv");
    m.fake("systemctl");
    for words in [
        &["trial"][..],
        &["trial", "--deadline"],
        &["trial", "--force"],
    ] {
        assert_eq!(
            said(&m.run(words)),
            ok("reboot already underway\n"),
            "{words:?}"
        );
    }
    assert_eq!(m.fake("grub-editenv"), "");
    assert_eq!(m.fake("systemctl"), "");
    // A fresh boot clears /run, so a trial can run again.
    fs::remove_file(m.path("fake/signal-reboot")).unwrap();
    m.boots("one");
    assert_eq!(said(&m.run(&["trial"])), ok(""));
    assert!(m.fake("systemctl").ends_with("reboot\n"));
}

#[test]
fn a_killed_grub_editenv_leaves_grubenv_intact() {
    let m = queued();
    let boot = m.path("boot/grub/grubenv");
    let fallback = m.path("boot-fallback/grub/grubenv");
    let intact = "# GRUB Environment Block\nintact\n";
    fs::write(&boot, intact).unwrap();
    fs::write(&fallback, intact).unwrap();
    // Simulate grub-editenv opening its target with O_TRUNC and dying before writing.
    m.set("truncate-editenv", "");
    assert_eq!(said(&m.run(&["trial"])).0, Some(1));
    assert_eq!(fs::read_to_string(&boot).unwrap(), intact);
    assert_eq!(fs::read_to_string(&fallback).unwrap(), intact);
    assert!(!m.path("boot/grub/grubenv.tmp").exists());
    assert!(!m.path("boot-fallback/grub/grubenv.tmp").exists());
}

#[test]
fn a_trial_does_not_touch_grubenv_when_the_system_is_stopping() {
    let m = queued();
    m.set("stopping", "");
    for words in [
        &["trial"][..],
        &["trial", "--deadline"],
        &["trial", "--force"],
    ] {
        assert_eq!(
            said(&m.run(words)),
            ok("system is shutting down; trial postponed\n"),
            "{words:?}"
        );
    }
    assert_eq!(m.state("boot-trying"), None);
    assert_eq!(m.fake("grub-editenv"), "");
    assert!(!m.fake("systemctl").contains("reboot"));
}

#[test]
fn watch_does_not_kick_a_trial_while_rebooting() {
    let m = queued();
    with_busy_unit(&m, "box-backup.service");
    fs::create_dir_all(m.path("run/box-boot")).unwrap();
    fs::write(m.path("run/box-boot/rebooting"), "").unwrap();
    m.set(
        "events",
        r#"{"MESSAGE_ID":"9d1aaa27d60140bd96365438aad20286","UNIT":"box-backup.service","_SYSTEMD_UNIT":"init.scope"}
"#,
    );
    let out = m.run(&["watch"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(m.fake("systemctl"), "");
}

#[test]
fn a_check_reboot_also_blocks_a_concurrent_trial_until_the_next_boot() {
    let m = queued();
    m.run(&["trial"]);
    m.boots("two");
    m.set("sshd-down", "");
    assert_eq!(said(&m.run(&["check"])), ok(""));
    assert!(m.fake("systemctl").ends_with("reboot\n"));
    // Another trial queued during that shutdown must wait instead of editing grubenv.
    m.system("three", "k3", "i1", "quiet");
    m.menu(&["one", "two", "three"]);
    fs::write(m.path("state/boot-trial"), format!("{}\n", m.sys("three"))).unwrap();
    m.fake("grub-editenv");
    m.fake("systemctl");
    assert_eq!(
        said(&m.run(&["trial", "--force"])),
        ok("reboot already underway\n")
    );
    assert_eq!(m.fake("grub-editenv"), "");
    assert_eq!(m.fake("systemctl"), "");
    // After the reboot clears /run, the queued trial runs normally.
    m.boots("one");
    assert_eq!(said(&m.run(&["trial"])), ok(""));
    assert!(m.fake("systemctl").ends_with("reboot\n"));
}

#[test]
fn a_held_heavy_slot_postpones_a_trial_until_released_or_forced() {
    for lock_name in ["slot1", "all"] {
        let m = queued();
        let heavy = m.path("heavy");
        fs::create_dir_all(&heavy).unwrap();
        fs::write(heavy.join("slot1"), "").unwrap();
        fs::write(heavy.join("slot2"), "").unwrap();
        fs::write(heavy.join("all"), "").unwrap();
        let path = m.path("config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        config["heavyDir"] = serde_json::json!(heavy);
        fs::write(&path, config.to_string()).unwrap();

        let mut holder = Command::new("sh")
            .args([
                "-c",
                "exec 9<\"$1\"; flock -x 9; printf locked; read -r _ || true",
                "_",
            ])
            .arg(heavy.join(lock_name))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0u8; 6];
        holder
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready)
            .unwrap();
        assert_eq!(&ready, b"locked", "{lock_name}");
        for words in [&["trial"][..], &["trial", "--deadline"]] {
            assert_eq!(
                said(&m.run(words)),
                ok("work running; trial postponed\n"),
                "{lock_name} {words:?}"
            );
        }
        assert!(!m.fake("systemctl").contains("reboot"), "{lock_name}");
        assert_eq!(m.state("boot-trying"), None, "{lock_name}");

        drop(holder.stdin.take());
        assert!(holder.wait().unwrap().success(), "{lock_name}");
        assert_eq!(said(&m.run(&["trial"])), ok(""), "{lock_name}");
        assert!(m.fake("systemctl").ends_with("reboot\n"), "{lock_name}");
    }
}
