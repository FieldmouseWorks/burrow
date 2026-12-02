use super::*;
use std::fs;

const REPO: &str = "sam/box";

struct Machine {
    dir: tempfile::TempDir,
    cfg: Config,
    settings: burrow_settings::Config,
}

const PATIENT: Patience = Patience {
    lock: Duration::from_secs(5),
};

impl Machine {
    fn new() -> Self {
        Self::with(&[REPO])
    }

    /// A machine whose conaryd may have `conaryd`, each repo with a flow
    /// configuration of its own.
    fn with(conaryd: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = |name: &str| dir.path().join(name);
        let settings = burrow_settings::Config {
            overlay: p("overlay.json"),
            allowed: vec![REPO.into(), "sam/web".into()],
            landing_record: Some(p("owners.json")),
            conaryd: conaryd.iter().map(|r| r.to_string()).collect(),
            ..Default::default()
        };
        fs::write(p("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
        // conaryd's events file as burrow renders it, for every repo it may
        // have, each with its own flow configuration (spelled in another
        // case than the setting's, as GitHub's names may be), loaded by
        // Conary's own loader, as the machine's build does.
        let files: serde_json::Map<String, serde_json::Value> = conaryd
            .iter()
            .map(|r| (r.to_uppercase(), serde_json::json!(Self::file_of(r))))
            .collect();
        let template = serde_json::json!({
            "listen": "127.0.0.1:8091",
            "secret_path": p("secret"),
            "repos": conaryd,
            "data": p("data"),
            "flow_config": files,
            "policy": p("policy.json"),
            "token_command": "/bin/false",
            "anchor_repo": null,
            "worker": "/bin/cn",
        });
        fs::write(p("events-template.json"), template.to_string()).unwrap();
        conary_github::flow::schema::load::<Runtime>(&fs::read(p("events-template.json")).unwrap())
            .unwrap();
        let cfg = Config {
            settings: p("settings.json"),
            data: p("data"),
            conaryd: Some(Conaryd {
                events_template: p("events-template.json"),
                events: p("events.json"),
                serial: p("events-serial"),
                started: p("conaryd-started"),
                given: p("conaryd-given"),
            }),
            renovate_lock: Some(p("run.lock")),
        };
        Self { dir, cfg, settings }
    }

    /// The flow configuration burrow renders for `repo`.
    fn file_of(repo: &str) -> String {
        format!("/flow/{repo}.json")
    }

    /// The repo given to conaryd: on its list again, if a deploy took it
    /// off (`unlist`), and set to it.
    fn set(&self, owner: &str) {
        fs::write(
            &self.cfg.settings,
            serde_json::to_vec(&self.settings).unwrap(),
        )
        .unwrap();
        self.set_repo(REPO, owner);
    }

    /// The repo taken off burrow.landing.conaryd, as a deploy does: the
    /// one way a repo goes back from conaryd now that `settings landing
    /// OWNER/REPO steward` is refused (burrow#1310).
    fn unlist(&self) {
        let narrower = burrow_settings::Config {
            conaryd: self
                .settings
                .conaryd
                .iter()
                .filter(|r| !r.eq_ignore_ascii_case(REPO))
                .cloned()
                .collect(),
            ..self.settings.clone()
        };
        fs::write(&self.cfg.settings, serde_json::to_vec(&narrower).unwrap()).unwrap();
    }

    /// renovate-run's run lock, held as a run of Renovate holds it.
    fn renovate(&self) -> fs::File {
        let lock = fs::File::create(self.dir.path().join("run.lock")).unwrap();
        lock.lock().unwrap();
        lock
    }

    fn set_repo(&self, repo: &str, owner: &str) {
        self.settings
            .command(&["landing".into(), repo.into(), owner.into()], "test")
            .unwrap();
    }

    fn run(&self) -> Moved {
        let moved = run(&self.cfg, &PATIENT).unwrap();
        self.exclusive();
        moved
    }

    fn holding(&self) -> Holding {
        Record::read(&self.dir.path().join("owners.json"))
            .unwrap()
            .holding(REPO)
    }

    /// The repos conaryd's events file gives it.
    fn given(&self) -> Vec<String> {
        let runtime: Runtime = read_json(&self.c().events).unwrap();
        runtime.repos.iter().map(ToString::to_string).collect()
    }

    /// Never both: the steward lands only what the record gives it, and
    /// conaryd is given only what the record gives conaryd.
    fn exclusive(&self) {
        // conaryd reads what it's given: Conary's own loader takes the
        // events file, and each repo given reads its own configuration.
        let (runtime, _) =
            conary_github::flow::schema::load::<Runtime>(&fs::read(&self.c().events).unwrap())
                .unwrap();
        for repo in &runtime.repos {
            assert_eq!(
                runtime.flow_config.of(repo).unwrap(),
                Path::new(&Self::file_of(&repo.to_string().to_lowercase()))
            );
        }
        let steward = self.holding().lands(Owner::Steward);
        let conaryd = self.given().iter().any(|r| r.eq_ignore_ascii_case(REPO));
        assert!(!(steward && conaryd), "both land {REPO}");
        let allowed = self.settings.snapshot().unwrap().repo_allowed(REPO);
        assert_eq!(conaryd, self.holding().lands(Owner::Conaryd) && allowed);
        // And conaryd runs only while it's given a repo (conary-flow's
        // condition): with none, it isn't started, so a machine that gives
        // it nothing needs none of what it reads.
        assert_eq!(
            self.c().given.exists(),
            !self.given().is_empty(),
            "conaryd's marker disagrees with its events file"
        );
    }

    /// The serial's count.
    fn serial(&self) -> u64 {
        read_serial(&self.c().serial).unwrap().unwrap().count
    }

    /// conaryd started again on the events file as it is now, as
    /// conary-flow-given says once it has.
    /// conaryd started again, on the publication the serial counts, as
    /// conary-flow-given says once it has.
    fn started(&self) {
        let serial = fs::read_to_string(&self.c().serial).unwrap();
        fs::write(&self.c().started, serial.split_whitespace().next().unwrap()).unwrap();
    }

    fn c(&self) -> &Conaryd {
        self.cfg.conaryd.as_ref().unwrap()
    }

    /// The flow's directory for the repo, as conaryd's pass opens it.
    fn flow_dir(&self) -> PathBuf {
        let data = self.dir.path().join("data");
        let repo: conary_core::op::Repo = REPO.parse().unwrap();
        let held = conary_github::flow::Data::open(&data, &repo).unwrap();
        held.path(0).parent().unwrap().to_path_buf()
    }
}

#[test]
fn a_run_of_renovate_under_way_keeps_the_steward_from_letting_go() {
    let m = Machine::new();
    // A run of Renovate's, holding renovate-run's run lock as it does from
    // before it reads the record until its Renovate exits, read the record
    // while the steward held the repo: it may merge there.
    let renovate = m.renovate();
    m.set("conaryd");
    m.run();
    for _ in 0..2 {
        let moved = m.run();
        assert!(moved.waiting.contains(REPO) && moved.moved.is_empty());
        let h = m.holding();
        assert_eq!((h.owner, h.to), (Owner::Steward, Some(Owner::Conaryd)));
        assert!(
            m.given().is_empty(),
            "conaryd given it while Renovate may merge"
        );
    }

    // Once it has ended, any later run reads the handover and merges nothing.
    // Its end changes what a run reads, so one under way as it comes goes
    // again (main.rs).
    let before = inputs(&m.cfg).unwrap();
    drop(renovate);
    assert_ne!(inputs(&m.cfg).unwrap(), before);
    let moved = m.run();
    assert_eq!(moved.moved.get(REPO), Some(&Owner::Conaryd));
    assert_eq!(m.given(), [REPO]);
}

#[test]
fn conaryd_lets_go_only_once_its_pass_and_workers_have_ended() {
    let m = Machine::new();
    m.set("conaryd");
    m.run();
    m.run();
    assert!(m.holding().lands(Owner::Conaryd));

    // A worker conaryd launched is still at work: its `.running` lock held.
    let dir = m.flow_dir();
    fs::write(dir.join("7-1.job"), b"{}").unwrap();
    let running = fs::File::create(dir.join("7-1.running")).unwrap();
    running.lock().unwrap();

    m.unlist();
    // Taken off conaryd's events file at once, and given to nobody until
    // conaryd has started again on that file.
    assert!(m.run().waiting.contains(REPO));
    assert!(m.given().is_empty() && !m.holding().lands(Owner::Steward));
    m.started();
    let cfg = m.cfg.clone();
    let run = std::thread::spawn(move || run(&cfg, &PATIENT).unwrap());
    // And while the worker runs.
    std::thread::sleep(Duration::from_millis(300));
    assert!(!run.is_finished());
    m.exclusive();
    assert!(m.given().is_empty());
    assert!(!m.holding().lands(Owner::Steward));

    running.unlock().unwrap();
    let moved = run.join().unwrap();
    assert_eq!(moved.moved.get(REPO), Some(&Owner::Steward));
    assert!(m.holding().lands(Owner::Steward));
    m.exclusive();
}

#[test]
fn a_pass_conaryd_has_under_way_is_waited_for() {
    let m = Machine::new();
    m.set("conaryd");
    m.run();
    m.run();
    m.unlist();
    m.run();
    m.started();
    let data = m.dir.path().join("data");
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    let pass = conary_github::flow::Data::open(&data, &repo).unwrap();
    // A pass that doesn't end in time fails the run, and the repo stays
    // with nobody until the next.
    let impatient = Patience {
        lock: Duration::from_millis(300),
    };
    assert!(run(&m.cfg, &impatient).is_err());
    m.exclusive();
    assert!(!m.holding().lands(Owner::Steward) && m.given().is_empty());
    let ends = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(pass);
    });
    assert_eq!(m.run().moved.get(REPO), Some(&Owner::Steward));
    ends.join().unwrap();
}

#[test]
fn a_run_cut_short_goes_on_from_the_record() {
    let m = Machine::new();
    let renovate = m.renovate();
    m.set("conaryd");
    m.run();
    // A restart: a fresh run reads the record, and doesn't start the
    // handover again (its generation stays).
    let again = m.run();
    assert!(again.started.is_empty());
    assert_eq!(m.holding().generation, 1);
    drop(renovate);
    assert_eq!(m.run().moved.get(REPO), Some(&Owner::Conaryd));
    // And once it's done, runs change nothing: conaryd's events file is
    // written once, so it's restarted once and launches nothing twice.
    let written = fs::metadata(&m.c().events).unwrap().modified().unwrap();
    for _ in 0..3 {
        assert_eq!(m.run(), Moved::default());
    }
    assert_eq!(
        fs::metadata(&m.c().events).unwrap().modified().unwrap(),
        written
    );
}

#[test]
fn set_back_mid_handover_the_owner_carries_on() {
    let m = Machine::new();
    // A run of Renovate's under way keeps the handover from completing.
    let renovate = m.renovate();
    m.set("conaryd");
    m.run();
    // Taken off conaryd's list before it's done: the handover ends there.
    m.unlist();
    let moved = m.run();
    assert!(moved.undone.contains(REPO));
    let h = m.holding();
    assert_eq!((h.owner, h.to, h.generation), (Owner::Steward, None, 2));
    assert!(h.lands(Owner::Steward));
    // Given again, it's a handover of its own.
    m.set("conaryd");
    assert!(m.run().waiting.contains(REPO));
    assert_eq!(m.holding().generation, 3);
    assert!(m.given().is_empty());
    drop(renovate);
    assert_eq!(m.run().moved.get(REPO), Some(&Owner::Conaryd));
}

#[test]
fn a_repo_conaryd_may_not_have_stays_or_goes_back_to_the_steward() {
    let m = Machine::new();
    assert!(
        m.settings
            .command(
                &["landing".into(), "sam/web".into(), "conaryd".into()],
                "test"
            )
            .is_err()
    );
    m.set("conaryd");
    m.run();
    m.run();
    assert!(m.holding().lands(Owner::Conaryd));
    // A deploy takes it off conaryd's list: it goes back to the steward,
    // through the same handover.
    let narrower = burrow_settings::Config {
        conaryd: vec![],
        ..m.settings.clone()
    };
    fs::write(&m.cfg.settings, serde_json::to_vec(&narrower).unwrap()).unwrap();
    assert!(m.run().waiting.contains(REPO));
    m.started();
    let moved = m.run();
    assert_eq!(moved.moved.get(REPO), Some(&Owner::Steward));
    assert!(m.given().is_empty());
}

#[test]
fn a_pause_is_its_own_switch() {
    let m = Machine::new();
    m.settings
        .command(&["pause".into(), REPO.into()], "test")
        .unwrap();
    m.set("conaryd");
    m.run();
    m.run();
    // The repo changed hands and is still paused; the pause didn't move
    // it, and conaryd isn't given it while it lasts.
    let decision = m.settings.decision(REPO).unwrap();
    assert!(!decision.allowed);
    assert!(decision.landing.lands(Owner::Conaryd));
    assert!(m.given().is_empty());
    m.settings
        .command(&["allow".into(), REPO.into()], "test")
        .unwrap();
    assert_eq!(m.run(), Moved::default());
    assert_eq!(m.given(), [REPO]);
    // Paused again, conaryd isn't given it, and it still holds it.
    m.settings
        .command(&["pause".into(), REPO.into()], "test")
        .unwrap();
    assert_eq!(m.run(), Moved::default());
    assert!(m.given().is_empty() && m.holding().lands(Owner::Conaryd));
}

#[test]
fn a_free_lock_is_no_release_until_conaryd_has_started_without_the_repo() {
    let m = Machine::new();
    m.set("conaryd");
    m.run();
    m.run();
    // conaryd started on the file that gave it the repo.
    m.started();
    m.unlist();
    // No pass and no worker: but a pass that read the old file may yet
    // take the lock, until conaryd has started again on the new one.
    for _ in 0..2 {
        assert!(m.run().waiting.contains(REPO));
        assert!(!m.holding().lands(Owner::Steward) && m.given().is_empty());
    }
    m.started();
    assert_eq!(m.run().moved.get(REPO), Some(&Owner::Steward));
}

#[test]
fn a_restart_counts_for_one_publication_only() {
    let m = Machine::new();
    m.set("conaryd");
    m.run();
    m.run();
    m.started();
    // Handed back: the file without the repo, and conaryd starts on it.
    m.unlist();
    m.run();
    m.started();
    let without = fs::read(&m.c().events).unwrap();
    // Set back before it's done, then handed back again: the file holds
    // what it held when conaryd last started, but it's a new publication,
    // and a pass that read the one in between may yet start.
    m.set("conaryd");
    assert!(m.run().undone.contains(REPO));
    m.unlist();
    assert!(m.run().waiting.contains(REPO));
    assert_eq!(fs::read(&m.c().events).unwrap(), without);
    assert!(!m.holding().lands(Owner::Steward) && m.given().is_empty());
    m.started();
    assert_eq!(m.run().moved.get(REPO), Some(&Owner::Steward));
}

#[test]
fn a_publication_cut_short_is_counted_before_it_can_count_as_a_restart() {
    let m = Machine::new();
    m.set("conaryd");
    m.run();
    m.run();
    m.started();
    let serial = fs::read(&m.c().serial).unwrap();
    m.unlist();
    m.run();
    // As if the run had been cut short between the file and its count:
    // conaryd's acknowledgment of the old count still matches the count.
    fs::write(&m.c().serial, &serial).unwrap();
    m.started();
    let moved = m.run();
    assert!(
        moved.waiting.contains(REPO),
        "an old restart counted for a new file"
    );
    assert!(!m.holding().lands(Owner::Steward) && m.given().is_empty());
    m.started();
    assert_eq!(m.run().moved.get(REPO), Some(&Owner::Steward));
}

#[test]
fn with_conaryd_gone_its_repo_comes_back_once_its_workers_have_exited() {
    let m = Machine::new();
    m.set("conaryd");
    m.run();
    m.run();
    assert!(m.holding().lands(Owner::Conaryd));
    // A deploy takes the last repo off burrow.landing.conaryd: conaryd no
    // longer runs, and burrow-landing still does.
    let dir = m.flow_dir();
    fs::write(dir.join("3-1.job"), b"{}").unwrap();
    let running = fs::File::create(dir.join("3-1.running")).unwrap();
    running.lock().unwrap();
    let narrower = burrow_settings::Config {
        conaryd: vec![],
        ..m.settings.clone()
    };
    fs::write(&m.cfg.settings, serde_json::to_vec(&narrower).unwrap()).unwrap();
    let cfg = Config {
        conaryd: None,
        ..m.cfg.clone()
    };
    let run = std::thread::spawn(move || run(&cfg, &PATIENT).unwrap());
    std::thread::sleep(Duration::from_millis(300));
    assert!(!run.is_finished());
    assert!(!m.holding().lands(Owner::Steward));
    running.unlock().unwrap();
    assert_eq!(run.join().unwrap().moved.get(REPO), Some(&Owner::Steward));
}

#[test]
fn nothing_moves_on_what_cant_be_read() {
    let m = Machine::new();
    m.set("conaryd");
    m.run();
    fs::write(m.dir.path().join("owners.json"), b"not json").unwrap();
    let before = fs::read(&m.c().events).unwrap();
    assert!(run(&m.cfg, &PATIENT).is_err());
    assert_eq!(fs::read(&m.c().events).unwrap(), before);
}

#[test]
fn conaryd_runs_only_while_it_is_given_a_repo() {
    let m = Machine::new();
    // Listed, but given nothing: the events file is there, conaryd's
    // marker isn't, so conary-flow isn't started (nor fails on what it
    // reads, on a machine without its credentials).
    m.run();
    assert!(m.c().events.exists() && !m.c().given.exists());
    // A marker put there by hand, holding no count, is taken away again.
    let before = m.serial();
    fs::write(&m.c().given, "").unwrap();
    m.run();
    assert!(!m.c().given.exists(), "a stray marker stayed");
    assert_eq!(m.serial(), before + 1);
    m.run();
    assert_eq!(m.serial(), before + 1);

    m.set("conaryd");
    m.run();
    m.run();
    assert!(m.c().given.exists());

    // A marker gone missing with the repo still given (a machine whose
    // burrow-landing predates it, or a hand's rm) is put back, and counted
    // as a publication even though the events file didn't change, so
    // conary-flow-given starts conaryd on it.
    let before = m.serial();
    fs::remove_file(&m.c().given).unwrap();
    m.run();
    assert!(m.c().given.exists());
    assert_eq!(m.serial(), before + 1);
    // Once there, a run changes nothing: conaryd isn't restarted for it.
    m.run();
    assert_eq!(m.serial(), before + 1);

    // The same, cut short between the marker and its count: the marker
    // is back, but the serial didn't count it. The next run still owes
    // conaryd that publication, and counts it once.
    let serial = fs::read(&m.c().serial).unwrap();
    fs::remove_file(&m.c().given).unwrap();
    m.run();
    assert_eq!(m.serial(), before + 2);
    fs::write(&m.c().serial, &serial).unwrap();
    assert!(m.c().given.exists());
    m.run();
    assert_eq!(m.serial(), before + 2, "a recovery cut short was lost");
    m.run();
    assert_eq!(m.serial(), before + 2);

    // Taken off its last repo, the marker goes with the publication that
    // takes it off, so conaryd's restart on it stops it for good.
    m.unlist();
    m.run();
    assert!(m.given().is_empty() && !m.c().given.exists());
    m.started();
    assert_eq!(m.run().moved.get(REPO), Some(&Owner::Steward));
    assert!(!m.c().given.exists());
}

#[test]
fn each_repo_given_reads_its_own_flow_configuration() {
    const WEB: &str = "sam/web";
    let m = Machine::with(&[REPO, WEB]);
    // The flow configurations conaryd's events file gives, by repo.
    let files = || -> BTreeMap<String, PathBuf> {
        let runtime: Runtime = read_json(&m.c().events).unwrap();
        match runtime.flow_config {
            FlowConfig::Each(files) => files,
            FlowConfig::One(path) => panic!("one flow configuration for every repo: {path:?}"),
        }
    };
    // Given none, conaryd's events file names none: the template's files
    // for the repos it may have are left out with them.
    m.run();
    assert!(m.given().is_empty() && files().is_empty());

    m.set("conaryd");
    m.run();
    assert_eq!(m.given(), [REPO]);
    assert_eq!(
        files(),
        BTreeMap::from([(REPO.to_string(), Machine::file_of(REPO).into())])
    );

    m.set_repo(WEB, "conaryd");
    m.run();
    assert_eq!(m.given(), [REPO, WEB]);
    assert_eq!(
        files(),
        BTreeMap::from([
            (REPO.to_string(), Machine::file_of(REPO).into()),
            (WEB.to_string(), Machine::file_of(WEB).into()),
        ])
    );

    // A template with no file for one (a build out of step with the
    // settings) gives conaryd that one not at all, and the other still.
    let mut template: serde_json::Value = read_json(&m.c().events_template).unwrap();
    template["flow_config"]
        .as_object_mut()
        .unwrap()
        .remove(&WEB.to_uppercase());
    fs::write(&m.c().events_template, template.to_string()).unwrap();
    m.run();
    assert_eq!(m.given(), [REPO]);
    assert_eq!(files().len(), 1);
}

#[test]
fn a_handover_from_the_steward_waits_on_no_release() {
    // The steward is gone (burrow#1310): nothing writes its release
    // marker, so a repo it held goes to conaryd at the run that starts the
    // handover, once no run of Renovate holds its lock.
    let m = Machine::new();
    m.set("conaryd");
    let moved = m.run();
    assert_eq!(moved.started.get(REPO), Some(&Owner::Conaryd));
    assert_eq!(moved.moved.get(REPO), Some(&Owner::Conaryd));
    assert!(moved.waiting.is_empty(), "{moved:?}");
    assert!(m.holding().lands(Owner::Conaryd));
    assert_eq!(m.given(), [REPO]);
}
