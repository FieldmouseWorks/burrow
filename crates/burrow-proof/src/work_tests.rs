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
