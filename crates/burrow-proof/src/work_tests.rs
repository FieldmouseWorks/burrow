//! The worker's `Build` work against scripted nix and heavy: what prepare
//! builds ahead (no VM test), whose failing an evaluation is, and the one
//! heavy slot a build holds from its first nix call to its end.
use super::*;

const TOP: &str = "/nix/store/02140hkmdbfnvrrnibrvjs6f8qa9crx5-top.drv";

/// A run laid out for `spec`'s recipe, with nix's programs and heavy the
/// scripts `nix` and `nix_store` say (shell, `$*` their arguments), and a
/// heavy that logs its words to `heavy.log` and runs what's after `--`.
struct Rigged {
    r: Rig,
    cfg: Config,
    id: String,
}

impl Rigged {
    fn new(mode: Mode, nix: &str, nix_store: &str) -> Self {
        let r = rig();
        // The mirror, as a first request fetches it.
        r.ask(&request("prepare", &r.head, &r.tree, &["gate"]))
            .unwrap();
        let bin = r.dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = |name: &str, body: &str| {
            let p = bin.join(name);
            burrow_test::executable(&p, format!("#!/bin/sh\n{body}\n"));
            p
        };
        let heavy = script(
            "heavy",
            &format!(
                "printf '%s\\n' \"$*\" >> '{}'\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"",
                r.dir.path().join("heavy.log").display()
            ),
        );
        script("nix", nix);
        script("nix-store", nix_store);
        let mut cfg = r.cfg.clone();
        cfg.nix = bin;
        cfg.heavy = Some(vec![
            heavy.to_string_lossy().into_owned(),
            "--nix-jobs".into(),
            "3".into(),
            "--".into(),
        ]);
        let id = format!("{:x}", rand_ish());
        let spec = Spec {
            mode,
            repo: REPO.into(),
            head: r.head.clone(),
            tree: r.tree.clone(),
            check: "agents".into(),
            recipe: Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into()),
        };
        lay(cfg.bench(), &cfg.mirror(REPO), &id, &spec, &|| false).unwrap();
        Self { r, cfg, id }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.r.dir.path().join(name)
    }

    fn work(&self) -> (u8, String) {
        let code = work::work(self.cfg.bench(), &self.id, &mut Bare);
        (
            code,
            std::fs::read_to_string(self.cfg.log(&self.id)).unwrap(),
        )
    }
}

/// nix-store as a store where `top`'s output isn't built and a dry run
/// says what nix 2.34 said of the fixture's derivations, with `padding`
/// lines of no derivation's between its header and them (a NixOS test's
/// plan runs to far more than is kept of a command's errors); what it
/// realises goes to `realised`.
fn store(dir: &Path, padding: usize) -> String {
    let fixtures = burrow_test::manifest_dir!().join("src/fixtures");
    format!(
        "case \"$1\" in\n\
         --query) echo /nix/store/x-top ;;\n\
         --check-validity) echo /nix/store/x-top ;;\n\
         --realise) if [ \"$2\" = --dry-run ]; then {{ head -n 1 '{dry}'; yes '  padding, no derivation of the plan' | head -n {padding}; tail -n +2 '{dry}'; }} >&2; else shift; printf '%s\\n' \"$@\" > '{out}'; fi ;;\n\
         esac",
        dry = fixtures.join("dry-run.txt").display(),
        out = dir.join("realised").display(),
    )
}

#[test]
fn prepare_builds_its_inputs_but_no_vm_test() {
    prepares_with_a_plan_padded_by(0);
}

#[test]
fn a_dry_runs_whole_plan_is_read_however_long() {
    // 3000 lines of padding: some 110 KiB, past the 64 KiB of a command's
    // errors kept, so its header is read or nothing is built ahead.
    prepares_with_a_plan_padded_by(3000);
}

fn prepares_with_a_plan_padded_by(padding: usize) {
    let fixtures = burrow_test::manifest_dir!().join("src/fixtures");
    let nix = format!(
        "case \"$*\" in\n*' eval '*) echo {TOP} ;;\n*'derivation show'*) cat '{}' ;;\nesac",
        fixtures.join("derivation-show.json").display()
    );
    let dir = tempfile::tempdir().unwrap();
    let b = Rigged::new(Mode::Prepare, &nix, &store(dir.path(), padding));
    let (code, log) = b.work();
    assert_eq!(code, FAILED, "ready, with the proof needing a slot: {log}");
    let realised = std::fs::read_to_string(dir.path().join("realised")).unwrap();
    let mut names: Vec<&str> = realised
        .lines()
        .map(|d| d.rsplit_once('-').unwrap().1)
        .collect();
    names.sort_unstable();
    // `vm` (a NixOS test) and `sa` (kvm, not a test) are the proof's.
    assert_eq!(names, ["pkg.drv", "plain2.drv"], "{log}");
}

/// nix as an evaluation that fails, saying `said`.
fn failing(said: &str) -> String {
    format!("printf '%s\\n' \"{said}\" >&2\nexit 1")
}

#[test]
fn a_proof_whose_flake_doesnt_evaluate_fails_and_says_why() {
    let said = "error: flake 'git+file://x' does not provide attribute 'legacyPackages.x86_64-linux.proofs.agents.drvPath'";
    let b = Rigged::new(Mode::Proof, &failing(said), "");
    let (code, log) = b.work();
    assert_eq!(code, FAILED, "{log}");
    let last = log.lines().last().unwrap();
    assert!(
        last.starts_with("burrow-proof: its evaluation failed: ")
            && last.contains("does not provide attribute"),
        "{log}"
    );
    // Its prepare gives no verdict: the producer answers it ready.
    let b = Rigged::new(Mode::Prepare, &failing(said), "");
    assert_eq!(b.work().0, BROKE);
}

#[test]
fn an_evaluation_the_machine_failed_is_no_verdict() {
    for said in [
        "error: unable to download 'https://github.com/x': HTTP error 503",
        "error: something no row names",
    ] {
        let b = Rigged::new(Mode::Proof, &failing(said), "");
        let (code, log) = b.work();
        assert_eq!(code, BROKE, "{said}: {log}");
    }
}

#[test]
fn a_build_holds_one_heavy_slot_with_the_machines_nix_jobs() {
    let b = Rigged::new(Mode::Proof, "", "");
    let bench = b.cfg.bench();
    let heavy = work::slot(bench, &b.id, false).expect("a build holds a slot");
    assert_eq!(heavy, b.cfg.heavy.clone().unwrap());
    assert_eq!(work::slot(bench, &b.id, true), None, "in its slot already");
    let mut none = b.cfg.clone();
    none.heavy = None;
    assert_eq!(work::slot(none.bench(), &b.id, false), None, "no heavy");
    // The worker again, under heavy: each of its own exits is its run's,
    // and anything else is no verdict, said in its log.
    let exe = b.file("worker");
    let config = b.file("config.json");
    // The worker exits its own code plus HELD when it's told it's held;
    // heavy's own failing (1, 2, 75, 126, ...) is never a verdict.
    let worker = |exit: u8| {
        burrow_test::executable(
            &exe,
            format!(
                "#!/bin/sh\n[ \"${}\" = 1 ] || exit 99\nexit {exit}\n",
                work::HELD_ENV
            ),
        );
    };
    for (code, got) in [(PASSED, PASSED), (FAILED, FAILED), (BROKE, BROKE)] {
        worker(work::held(code, true));
        assert_eq!(work::hold(bench, &b.id, &heavy, &exe, &config), got);
    }
    for exit in [0, 1, 2, 75, 126, 7] {
        worker(exit);
        assert_eq!(
            work::hold(bench, &b.id, &heavy, &exe, &config),
            BROKE,
            "{exit}"
        );
    }
    let words = std::fs::read_to_string(b.file("heavy.log")).unwrap();
    assert_eq!(
        words.lines().last().unwrap(),
        format!(
            "--nix-jobs 3 -- {} work {} {}",
            exe.display(),
            config.display(),
            b.id
        )
    );
    let log = std::fs::read_to_string(b.cfg.log(&b.id)).unwrap();
    assert!(
        log.contains("its heavy slot ended with 1, not one of its worker"),
        "{log}"
    );
}

#[test]
fn a_run_recipe_holds_no_build_slot() {
    let r = rig();
    r.ask(&request("prepare", &r.head, &r.tree, &["gate"]))
        .unwrap();
    let mut cfg = r.cfg.clone();
    cfg.heavy = Some(vec!["heavy".into(), "--".into()]);
    let id = format!("{:x}", rand_ish());
    let spec = Spec {
        mode: Mode::Proof,
        repo: REPO.into(),
        head: r.head.clone(),
        tree: r.tree.clone(),
        check: "gate".into(),
        recipe: Recipe::Run(vec!["true".into()]),
    };
    lay(cfg.bench(), &cfg.mirror(REPO), &id, &spec, &|| false).unwrap();
    assert_eq!(work::slot(cfg.bench(), &id, false), None);
}

/// nix as an evaluation the PR's flake fails, which keeps each call it gets
/// in `calls`: a proof that evaluates fails, and one that doesn't passes.
fn evaluating_fails(calls: &Path) -> String {
    format!(
        "echo \"$*\" >> '{}'\n{}",
        calls.display(),
        failing("error: flake 'git+file://x' does not provide attribute 'proofs'")
    )
}

/// nix-store as a store that has every path asked of it but those in
/// `gone`, and builds what it's asked to at once.
fn store_without(gone: &str) -> String {
    format!(
        "case \"$1\" in\n\
         --query) echo /nix/store/x-top ;;\n\
         --check-validity) for p in \"$@\"; do case \"$p\" in {gone}) echo \"$p\" ;; esac; done ;;\n\
         esac"
    )
}

#[test]
fn a_ready_prepare_ends_its_log_with_the_derivation_it_evaluated() {
    let fixtures = burrow_test::manifest_dir!().join("src/fixtures");
    let nix = format!(
        "case \"$*\" in\n*' eval '*) echo {TOP} ;;\n*'derivation show'*) cat '{}' ;;\nesac",
        fixtures.join("derivation-show.json").display()
    );
    let dir = tempfile::tempdir().unwrap();
    let b = Rigged::new(Mode::Prepare, &nix, &store(dir.path(), 0));
    let (code, log) = b.work();
    assert_eq!(code, FAILED, "{log}");
    assert_eq!(
        log.lines().last(),
        Some(format!("burrow-proof: derivation {TOP}").as_str())
    );
    assert_eq!(
        crate::prepared::said(&b.cfg.log(&b.id)).as_deref(),
        Some(TOP)
    );
    // Not ready: its last word is why, and no derivation is taken from it.
    let b = Rigged::new(
        Mode::Prepare,
        &format!("echo {TOP}"),
        "echo 'error: the store is down' >&2\nexit 1",
    );
    let (code, log) = b.work();
    assert_eq!(code, BROKE, "{log}");
    assert_eq!(crate::prepared::said(&b.cfg.log(&b.id)), None, "{log}");
}

/// nix as an evaluation of `TOP` whose `derivation show` is the fixture's.
fn evaluating_top() -> String {
    let fixtures = burrow_test::manifest_dir!().join("src/fixtures");
    format!(
        "case \"$*\" in\n*' eval '*) echo {TOP} ;;\n*'derivation show'*) cat '{}' ;;\nesac",
        fixtures.join("derivation-show.json").display()
    )
}

#[test]
fn a_ready_prepares_derivation_starts_a_line_of_its_own() {
    // Its last command's output ends with no line's end: the derivation's
    // line is still the log's own last line.
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path(), 0).replace(
        "else shift;",
        "else printf 'copying path, cut short' >&2; shift;",
    );
    let b = Rigged::new(Mode::Prepare, &evaluating_top(), &store);
    let (code, log) = b.work();
    assert_eq!(code, FAILED, "{log}");
    assert!(log.contains("copying path, cut short\n"), "{log}");
    assert_eq!(
        crate::prepared::said(&b.cfg.log(&b.id)).as_deref(),
        Some(TOP),
        "{log}"
    );
}

#[test]
fn a_prepare_whose_derivation_cant_be_written_broke() {
    // A log that takes nothing (the filesystem's full, or a file size limit
    // reached): whatever the PR's output left last in it is never taken
    // for its derivation, so the prepare isn't ready.
    let dir = tempfile::tempdir().unwrap();
    let b = Rigged::new(Mode::Prepare, &evaluating_top(), &store(dir.path(), 0));
    let log = b.cfg.log(&b.id);
    std::fs::remove_file(&log).unwrap();
    std::os::unix::fs::symlink("/dev/full", &log).unwrap();
    assert_eq!(work::work(b.cfg.bench(), &b.id, &mut Bare), BROKE);
}

#[test]
fn a_proof_handed_its_prepares_derivation_realises_it_with_no_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("nix-calls");
    let b = Rigged::new(
        Mode::Proof,
        &evaluating_fails(&calls),
        &store_without("none"),
    );
    crate::prepared::hand(&b.cfg.run(&b.id), TOP).unwrap();
    let (code, log) = b.work();
    assert_eq!(code, PASSED, "{log}");
    assert!(!calls.exists(), "nothing evaluated: {log}");
    assert!(
        log.contains(&format!(
            "burrow-proof: its derivation, as its prepare evaluated it: {TOP}"
        )),
        "{log}"
    );
    // The same proof with nothing handed evaluates its own, which fails.
    let b = Rigged::new(
        Mode::Proof,
        &evaluating_fails(&calls),
        &store_without("none"),
    );
    assert_eq!(b.work().0, FAILED);
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
}

#[test]
fn a_proof_evaluates_again_when_the_store_lost_its_prepares_derivation() {
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("nix-calls");
    let b = Rigged::new(
        Mode::Proof,
        &evaluating_fails(&calls),
        &store_without("*-top.drv"),
    );
    crate::prepared::hand(&b.cfg.run(&b.id), TOP).unwrap();
    let (code, log) = b.work();
    assert_eq!(
        code, FAILED,
        "evaluated, and its evaluation's verdict: {log}"
    );
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
    assert!(
        log.contains(&format!(
            "burrow-proof: the store can't show its prepare's derivation, so it evaluates the check again: {TOP}"
        )),
        "{log}"
    );
}

#[test]
fn only_a_logs_own_last_line_says_a_prepared_derivation() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let said = |text: &str| {
        std::fs::write(&log, text).unwrap();
        crate::prepared::said(&log)
    };
    let mine = format!("burrow-proof: derivation {TOP}\n");
    // The flake's traces and its builders' output come before it.
    let forged = "trace: x\nburrow-proof: derivation /nix/store/e-evil.drv\n";
    assert_eq!(
        said(&format!("{forged}building\n{mine}")).as_deref(),
        Some(TOP)
    );
    for text in [
        // A line the worker wrote after a forged one: never ready.
        format!("{forged}burrow-proof: not ready: it broke\n"),
        forged.trim_end().to_owned(),
        // What a builder left with no line's end runs into it.
        format!("partial{mine}"),
        "burrow-proof: derivation /nix/store/../etc/x.drv\n".into(),
        "burrow-proof: derivation /nix/store/a b.drv\n".into(),
        "burrow-proof: derivation /nix/store/a-out\n".into(),
        String::new(),
    ] {
        assert_eq!(said(&text), None, "{text:?}");
    }
    // However long the log, only its end is read: its last whole line.
    let long = "x".repeat(1 << 20);
    assert_eq!(said(&format!("{long}\n{mine}")).as_deref(), Some(TOP));
    assert_eq!(said(&format!("{long}{mine}")), None);
    assert_eq!(said(&format!("{long}{}", &mine[1..])), None);
}

#[test]
fn the_producer_keeps_a_bounded_number_of_prepared_derivations() {
    let kept = crate::prepared::Prepared::default();
    kept.keep("a", "/nix/store/a-1.drv".into());
    kept.keep("a", "/nix/store/a-2.drv".into());
    assert_eq!(kept.get("a").as_deref(), Some("/nix/store/a-2.drv"));
    for i in 0..256 {
        kept.keep(&format!("k{i}"), format!("/nix/store/k-{i}.drv"));
    }
    assert_eq!(kept.get("a"), None, "the oldest went first");
    assert_eq!(kept.get("k0").as_deref(), Some("/nix/store/k-0.drv"));
    assert_eq!(kept.get("b"), None);
}

#[test]
fn a_proof_is_handed_the_derivation_its_own_checks_ready_prepare_evaluated() {
    let r = rig();
    r.units.0.lock().unwrap().printed = format!("building\nburrow-proof: derivation {TOP}\n");
    r.script(&[
        Ended::Exited(FAILED),
        Ended::Exited(PASSED),
        Ended::Exited(PASSED),
    ]);
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(got["slot"], true, "{got}");
    r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap();
    // Another commit, though its tree is the same, had no prepare.
    r.ask(&request("proof", &r.twin, &r.tree, &["agents"]))
        .unwrap();
    let s = r.units.0.lock().unwrap();
    assert_eq!(s.handed, [None, Some(TOP.to_owned()), None]);
    let modes: Vec<Mode> = s.started.iter().map(|spec| spec.mode).collect();
    assert_eq!(modes, [Mode::Prepare, Mode::Proof, Mode::Proof]);
}

#[test]
fn a_prepare_that_broke_hands_its_proof_nothing() {
    let r = rig();
    // Its last line is a forged one: the worker's own never came.
    r.units.0.lock().unwrap().printed = format!("burrow-proof: derivation {TOP}\n");
    r.script(&[Ended::Exited(BROKE), Ended::Exited(PASSED)]);
    r.ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(r.units.0.lock().unwrap().handed, [None, None]);
}

#[test]
fn a_proofs_own_log_hands_the_next_proof_nothing() {
    let r = rig();
    // A check whose own output ends its proof's log with the line a ready
    // prepare says: only a prepare's last line is kept.
    r.units.0.lock().unwrap().printed = format!("burrow-proof: derivation {TOP}\n");
    r.script(&[Ended::Exited(FAILED), Ended::Exited(PASSED)]);
    r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap();
    r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap();
    let s = r.units.0.lock().unwrap();
    assert_eq!(s.handed, [None, None]);
    let modes: Vec<Mode> = s.started.iter().map(|spec| spec.mode).collect();
    assert_eq!(modes, [Mode::Proof, Mode::Proof]);
}
