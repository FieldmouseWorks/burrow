use super::*;
use std::cell::{Cell, RefCell};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, SystemTime};

fn names(ns: &[&str]) -> Vec<String> {
    ns.iter().map(|n| (*n).to_owned()).collect()
}

fn drv(name: &str) -> String {
    format!("/nix/store/{:0>32}-{name}.drv", name.len())
}

fn drvs(ns: &[&str]) -> BTreeMap<String, String> {
    ns.iter().map(|n| ((*n).to_owned(), drv(n))).collect()
}

fn key(checks: &[&str]) -> Key {
    Key::new(
        "c0ffee",
        "7ree",
        "x86_64-linux",
        "nix (Nix) 2.31.2",
        &names(checks),
    )
}

fn me() -> u32 {
    euid().expect("this process's user")
}

fn kept() -> (tempfile::TempDir, Kept) {
    let dir = tempfile::tempdir().unwrap();
    let kept = Kept::open(dir.path().join("negative-base"), me()).expect("a directory of its own");
    (dir, kept)
}

/// The file an entry for `key` is kept in: the only `.json` there.
fn entry_file(k: &Kept) -> PathBuf {
    let mut files: Vec<_> = fs::read_dir(&k.dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    files.pop().unwrap()
}

fn evaluated(stdout: &str) -> Result<Output> {
    Ok(Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: format!("{stdout}\n").into_bytes(),
        stderr: Vec::new(),
    })
}

fn failed() -> Result<Output> {
    Ok(Output {
        status: std::process::ExitStatus::from_raw(1 << 8),
        stdout: Vec::new(),
        stderr: b"error: attribute 'gone' missing".to_vec(),
    })
}

/// Nothing kept is nothing taken; once kept, the same base's checks are
/// what it gave, as it gave them.
#[test]
fn a_kept_base_is_taken_back() {
    let (_d, k) = kept();
    let key = key(&["b", "a"]);
    assert_eq!(k.get(&key), None);
    k.put(&key, &drvs(&["a", "b"]));
    assert_eq!(k.get(&key), Some(drvs(&["a", "b"])));
    let mode = fs::metadata(entry_file(&k)).unwrap().mode();
    assert_eq!(mode & 0o077, 0, "{mode:o}");
}

/// Another commit (even of the same tree), tree, system, nix, or set of
/// checks takes nothing kept for this one.
#[test]
fn another_base_or_evaluator_or_set_of_checks_takes_nothing() {
    let (_d, k) = kept();
    let checks = names(&["a", "b"]);
    let kept_key = key(&["a", "b"]);
    k.put(&kept_key, &drvs(&["a", "b"]));
    let others = [
        Key::new(
            "bad5eed",
            "7ree",
            "x86_64-linux",
            "nix (Nix) 2.31.2",
            &checks,
        ),
        Key::new(
            "c0ffee",
            "other",
            "x86_64-linux",
            "nix (Nix) 2.31.2",
            &checks,
        ),
        Key::new(
            "c0ffee",
            "7ree",
            "aarch64-linux",
            "nix (Nix) 2.31.2",
            &checks,
        ),
        Key::new(
            "c0ffee",
            "7ree",
            "x86_64-linux",
            "nix (Nix) 2.32.0",
            &checks,
        ),
        key(&["a"]),
        key(&["a", "b", "c"]),
    ];
    for other in &others {
        assert_eq!(k.get(other), None, "{other:?}");
    }
    assert_eq!(k.get(&kept_key), Some(drvs(&["a", "b"])));
}

/// An entry that isn't JSON, is another key's, lacks a check, has one
/// more, or names something that isn't a derivation in `/nix/store` is
/// evaluated again; so is one that isn't a plain file.
#[test]
fn a_broken_entry_is_evaluated_again() {
    let key = key(&["a", "b"]);
    let entry = |drvs: serde_json::Value, key: &Key| {
        serde_json::json!({ "key": key, "drvs": drvs }).to_string()
    };
    let other = Key::new(
        "bad5eed",
        "7ree",
        "x86_64-linux",
        "nix (Nix) 2.31.2",
        &names(&["a", "b"]),
    );
    let broken = [
        "{ not json".to_owned(),
        String::new(),
        entry(serde_json::json!(drvs(&["a", "b"])), &other),
        entry(serde_json::json!(drvs(&["a"])), &key),
        entry(serde_json::json!(drvs(&["a", "b", "c"])), &key),
        entry(
            serde_json::json!({ "a": drv("a"), "b": "/tmp/b.drv" }),
            &key,
        ),
        entry(
            serde_json::json!({ "a": drv("a"), "b": "/nix/store/b" }),
            &key,
        ),
        entry(
            serde_json::json!({ "a": drv("a"), "b": "/nix/store/x/../../etc.drv" }),
            &key,
        ),
        entry(
            serde_json::json!({ "a": drv("a"), "b": "/nix/store/b c.drv" }),
            &key,
        ),
    ];
    for text in &broken {
        let (_d, k) = kept();
        k.put(&key, &drvs(&["a", "b"]));
        let file = entry_file(&k);
        fs::write(&file, text).unwrap();
        assert_eq!(k.get(&key), None, "{text}");
    }
    let (d, k) = kept();
    k.put(&key, &drvs(&["a", "b"]));
    let file = entry_file(&k);
    let elsewhere = d.path().join("elsewhere.json");
    fs::rename(&file, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    assert_eq!(k.get(&key), None, "a link");
}

/// Nothing is kept that isn't a derivation in `/nix/store` for each of the
/// key's checks, and no more.
#[test]
fn only_a_derivation_for_each_check_is_kept() {
    let key = key(&["a", "b"]);
    let mut not_drv = drvs(&["a", "b"]);
    not_drv.insert("b".into(), "/home/me/b.drv".into());
    for partial in [
        drvs(&["a"]),
        drvs(&["a", "b", "c"]),
        not_drv,
        BTreeMap::new(),
    ] {
        let (_d, k) = kept();
        k.put(&key, &partial);
        assert_eq!(fs::read_dir(&k.dir).unwrap().count(), 0, "{partial:?}");
    }
}

/// Only an evaluation where every one of the base's checks gave its
/// derivation is kept: one that failed, was stopped (an error), or gave
/// something else keeps nothing. A check of the negative tree's own the
/// base hasn't got fails there, and isn't the base's to keep.
#[test]
fn only_a_whole_base_evaluation_is_kept() {
    let checks = names(&["a", "b"]);
    let all = names(&["a", "b", "new"]);
    let whole = || vec![evaluated(&drv("a")), evaluated(&drv("b")), failed()];
    assert_eq!(complete(&checks, &all, &whole()), Some(drvs(&["a", "b"])));
    let mut one_failed = whole();
    one_failed[1] = failed();
    assert_eq!(complete(&checks, &all, &one_failed), None);
    let mut stopped = whole();
    stopped[0] = Err(err(
        "a check's evaluation was stopped: the job ran short of memory",
    ));
    assert_eq!(complete(&checks, &all, &stopped), None);
    let mut not_drv = whole();
    not_drv[0] = evaluated("not a derivation");
    assert_eq!(complete(&checks, &all, &not_drv), None);
    assert_eq!(complete(&checks, &all, &whole()[..2]), None, "short");
    assert_eq!(complete(&[], &all, &whole()), None, "no checks");
}

/// A run with nothing kept evaluates the base and keeps it; the next run on
/// that base takes it, and evaluates only the negative tree. One whose
/// derivations the store no longer holds evaluates the base again, and
/// keeps that. One that didn't evaluate whole keeps nothing.
#[test]
fn a_miss_keeps_the_base_and_a_hit_takes_it() {
    let (_d, k) = kept();
    let all = names(&["a", "b", "new"]);
    let key = key(&["a", "b"]);
    let given = RefCell::new(Vec::new());
    let evaluate = |base: Option<Vec<Option<String>>>| {
        given.borrow_mut().push(base);
        Ok(vec![
            evaluated(&drv("a")),
            evaluated(&drv("b")),
            failed(),
            evaluated(&drv("a")),
            evaluated(&drv("b2")),
            evaluated(&drv("new")),
        ])
    };
    let held = Cell::new(true);
    let in_store = |_: &BTreeMap<String, String>| held.get();
    let first = through(Some((&k, &key)), &all, in_store, evaluate).unwrap();
    assert_eq!(first.len(), 6);
    assert_eq!(k.get(&key), Some(drvs(&["a", "b"])));
    through(Some((&k, &key)), &all, in_store, evaluate).unwrap();
    held.set(false);
    through(Some((&k, &key)), &all, in_store, evaluate).unwrap();
    assert_eq!(
        given.take(),
        [None, Some(vec![Some(drv("a")), Some(drv("b")), None]), None]
    );

    let (_d, k) = kept();
    let partial = |base: Option<Vec<Option<String>>>| {
        assert_eq!(base, None);
        Ok(vec![
            evaluated(&drv("a")),
            failed(),
            failed(),
            failed(),
            failed(),
            failed(),
        ])
    };
    through(Some((&k, &key)), &all, |_| true, partial).unwrap();
    assert_eq!(fs::read_dir(&k.dir).unwrap().count(), 0);
    let none = through(None, &all, |_| panic!("nothing kept to check"), evaluate);
    assert_eq!(none.unwrap().len(), 6);
}

/// Past [`KEPT`] entries, the least recently taken go first; what isn't an
/// entry of its own stays.
#[test]
fn the_least_recently_taken_go_first() {
    let (_d, k) = kept();
    fs::write(k.dir.join("notes.txt"), "mine").unwrap();
    fs::write(k.dir.join("a.json"), "mine").unwrap();
    let keyed = |c: &str| Key::new(c, "7ree", "x86_64-linux", "nix", &names(&["a"]));
    let keys: Vec<Key> = (0..KEPT + 3).map(|i| keyed(&format!("c{i}"))).collect();
    let long_ago = SystemTime::now() - Duration::from_secs(3600);
    for (i, key) in keys.iter().enumerate() {
        k.put(key, &drvs(&["a"]));
        // Each kept before the next, the first longest ago.
        let at = long_ago + Duration::from_secs(i as u64);
        let file = fs::File::open(k.dir.join(key.file())).unwrap();
        file.set_modified(at).unwrap();
    }
    let survivors: Vec<bool> = keys
        .iter()
        .map(|key| k.dir.join(key.file()).exists())
        .collect();
    assert_eq!(survivors, [vec![false; 3], vec![true; KEPT]].concat());
    // Taken, an old entry is the newest, and stays past newer ones.
    let (taken, untaken) = (&keys[3], &keys[4]);
    assert!(k.get(taken).is_some());
    for i in 0..KEPT - 1 {
        k.put(&keyed(&format!("n{i}")), &drvs(&["a"]));
    }
    assert!(k.get(taken).is_some(), "taken recently, it stays");
    assert_eq!(k.get(untaken), None, "never taken again, it went");
    assert_eq!(fs::read_to_string(k.dir.join("notes.txt")).unwrap(), "mine");
    assert_eq!(fs::read_to_string(k.dir.join("a.json")).unwrap(), "mine");
}

/// `BURROW_NEGATIVE_BASE_CACHE_DIR`, or the user's cache: set empty, or
/// relative, nothing is kept.
#[test]
fn where_entries_are_kept() {
    let os = |s: &'static str| Some(OsStr::new(s));
    let at = |s: &str| Some(PathBuf::from(s));
    assert_eq!(dir_from(os(""), os("/xdg"), os("/home/me")), None);
    assert_eq!(dir_from(os("kept"), os("/xdg"), os("/home/me")), None);
    assert_eq!(
        dir_from(os("/kept"), os("/xdg"), os("/home/me")),
        at("/kept")
    );
    assert_eq!(
        dir_from(None, os("/xdg"), os("/home/me")),
        at("/xdg/burrow-flake-check/negative-base")
    );
    assert_eq!(
        dir_from(None, os(""), os("/home/me")),
        at("/home/me/.cache/burrow-flake-check/negative-base")
    );
    assert_eq!(
        dir_from(None, os("xdg"), os("/home/me")),
        at("/home/me/.cache/burrow-flake-check/negative-base")
    );
    assert_eq!(dir_from(None, None, os("")), None);
    assert_eq!(dir_from(None, None, None), None);
}

/// The directory is made for this user alone; one another user owns,
/// others may write, or that's a link or a file keeps nothing.
#[test]
fn only_a_directory_of_this_users_own_keeps_entries() {
    let d = tempfile::tempdir().unwrap();
    let made = d.path().join("a/b/negative-base");
    assert!(Kept::open(made.clone(), me()).is_some());
    let mode = fs::metadata(&made).unwrap().mode();
    assert_eq!(mode & 0o077, 0, "{mode:o}");
    assert!(Kept::open(made.clone(), me() + 1).is_none(), "another's");
    let open = d.path().join("open");
    fs::create_dir(&open).unwrap();
    for others in [0o777, 0o770, 0o722] {
        burrow_test::permissions(&open, others);
        assert!(Kept::open(open.clone(), me()).is_none(), "{others:o}");
    }
    burrow_test::permissions(&open, 0o755);
    assert!(
        Kept::open(open.clone(), me()).is_some(),
        "readable, not writable"
    );
    let link = d.path().join("link");
    std::os::unix::fs::symlink(&made, &link).unwrap();
    assert!(Kept::open(link, me()).is_none(), "a link");
    let file = d.path().join("file");
    fs::write(&file, "").unwrap();
    assert!(Kept::open(file, me()).is_none(), "a file");
}

#[test]
fn a_derivation_is_a_drv_in_the_store() {
    assert!(is_drv(&drv("a")));
    assert!(is_drv(
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-test-driver.drv"
    ));
    for not in [
        "",
        "/nix/store/",
        "/nix/store/.drv",
        "/nix/store/a",
        "/nix/store/a.drv/b.drv",
        "/nix/store/../etc/passwd.drv",
        "/nix/store/a b.drv",
        "/nix/store/a\n.drv",
        "/tmp/a.drv",
        "nix/store/a.drv",
    ] {
        assert!(!is_drv(not), "{not:?}");
    }
}

#[test]
fn kept_file_matches_only_finished_entries_and_put_leaves_no_staging() {
    let valid = key(&["a"]).file();
    assert!(kept_file(OsStr::new(&valid)));
    for bad in [
        format!(".{valid}.123.0.tmp"),
        format!("{}abc123", burrow_process::durable::STAGING_PREFIX),
        valid.to_ascii_uppercase(),
        "a.json".to_owned(),
    ] {
        assert!(!kept_file(OsStr::new(&bad)), "{bad:?}");
    }

    let (_d, k) = kept();
    let k1 = key(&["a"]);
    k.put(&k1, &drvs(&["a"]));
    let entries: Vec<_> = fs::read_dir(&k.dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, [k1.file()]);
    let mode = fs::metadata(k.dir.join(k1.file())).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o600, "{mode:o}");

    let staging = format!("{}inflight", burrow_process::durable::STAGING_PREFIX);
    fs::write(k.dir.join(&staging), "in-flight").unwrap();
    for i in 0..KEPT + 2 {
        let ki = Key::new(
            &format!("k{i}"),
            "7ree",
            "x86_64-linux",
            "nix",
            &names(&["a"]),
        );
        k.put(&ki, &drvs(&["a"]));
    }
    assert!(
        k.dir.join(&staging).is_file(),
        "durable staging files must not be pruned"
    );
}
