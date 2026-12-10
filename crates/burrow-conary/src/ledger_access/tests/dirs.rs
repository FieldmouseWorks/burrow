use super::*;

#[test]
#[ignore = "sets ACLs, which a Nix build's seccomp filter refuses: checks.ledger-controller runs it"]
fn train_lock_directory_stays_writable_and_strips_on_retire() {
    let (_root, dir, _) = ledger();
    // Pre-existing train directory and lock file before a controller is set.
    let train = dir.join("train");
    std::fs::create_dir(&train).unwrap();
    burrow_test::permissions(&train, 0o755);
    let existing = train.join("aaaa.lock");
    std::fs::write(&existing, "").unwrap();
    burrow_test::permissions(&existing, 0o644);
    run(&dir, Some(ME()));
    assert!(
        entries(&acl(&train, ACCESS).expect("train gets access ACL")).contains(&(USER, ME(), 7))
    );
    assert!(
        entries(&acl(&train, DEFAULT).expect("train gets default ACL")).contains(&(USER, ME(), 7))
    );
    let existing_acl = acl(&existing, ACCESS).expect("existing lock gets access ACL");
    assert!(entries(&existing_acl).contains(&(USER, ME(), 6)));
    assert_eq!(existing_acl.perm(GROUP_OBJ), Some(4));
    assert_eq!(existing_acl.perm(MASK), Some(6));
    // A lock created under train's default ACL stays writable on the next run,
    // while a directory in train is closed as an unshared directory is.
    let created = train.join("bbbb.lock");
    std::fs::write(&created, "").unwrap();
    let sub = train.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let nested = sub.join("nested");
    std::fs::write(&nested, "").unwrap();
    run(&dir, Some(ME()));
    assert!(
        entries(&acl(&train, ACCESS).expect("train keeps access ACL")).contains(&(USER, ME(), 7))
    );
    assert!(
        entries(&acl(&train, DEFAULT).expect("train keeps default ACL")).contains(&(USER, ME(), 7))
    );
    let created_acl = acl(&created, ACCESS).expect("created lock keeps access ACL");
    assert!(entries(&created_acl).contains(&(USER, ME(), 6)));
    assert_eq!(
        acl(&sub, ACCESS),
        None,
        "unexpected subdir in train stripped"
    );
    assert_eq!(acl(&sub, DEFAULT), None);
    assert_eq!(mode(&sub), 0o700, "unexpected subdir in train closed");
    assert_eq!(acl(&nested, ACCESS), None);
    // etags is still stripped.
    assert_eq!(acl(&dir.join("etags"), ACCESS), None);
    // Retiring the controller strips train and its lock files cleanly.
    run(&dir, None);
    assert_eq!(named(&dir), Vec::<u32>::new());
    assert_eq!(acl(&train, ACCESS), None);
    assert_eq!(acl(&train, DEFAULT), None);
    assert_eq!(mode(&train), 0o755);
    for lock in [&existing, &created] {
        assert_eq!(acl(lock, ACCESS), None, "{lock:?}");
    }
    assert_eq!(mode(&existing), 0o644);
    // One made under train's default entries keeps the owning group's x
    // its default gave it, as a WRITABLE file the flow made does: no
    // write for anyone but its owner either way.
    assert_eq!(mode(&created), 0o654);
}

#[test]
#[ignore = "sets ACLs, which a Nix build's seccomp filter refuses: checks.ledger-controller runs it"]
fn a_link_in_train_leads_its_access_nowhere() {
    let (root, dir, outside) = ledger();
    let train = dir.join("train");
    std::fs::create_dir(&train).unwrap();
    symlink(&outside, train.join("evil.lock")).unwrap();
    symlink(dir.join("key"), train.join("key.lock")).unwrap();
    run(&dir, Some(ME()));
    assert_eq!(acl(&outside, ACCESS), None);
    assert_eq!(mode(&outside), 0o600);
    assert!(
        !entries(&acl(&dir.join("key"), ACCESS).unwrap()).contains(&(USER, ME(), 6)),
        "key stays read-only"
    );
    assert!(train.join("evil.lock").is_symlink());
    assert!(train.join("key.lock").is_symlink());
    // And train itself as a symlink to a directory outside the ledger.
    std::fs::remove_dir_all(&train).unwrap();
    let outside_dir = root.path().join("outside-dir");
    std::fs::create_dir(&outside_dir).unwrap();
    burrow_test::permissions(&outside_dir, 0o700);
    let outside_file = outside_dir.join("secret");
    std::fs::write(&outside_file, "secret").unwrap();
    burrow_test::permissions(&outside_file, 0o600);
    symlink(&outside_dir, &train).unwrap();
    run(&dir, Some(ME()));
    assert_eq!(acl(&outside_dir, ACCESS), None);
    assert_eq!(acl(&outside_dir, DEFAULT), None);
    assert_eq!(mode(&outside_dir), 0o700);
    assert_eq!(acl(&outside_file, ACCESS), None);
    assert_eq!(mode(&outside_file), 0o600);
    assert!(train.is_symlink());
    run(&dir, None);
    assert_eq!(mode(&outside_dir), 0o700);
    assert_eq!(mode(&outside_file), 0o600);
}

#[test]
#[ignore = "sets ACLs, which a Nix build's seccomp filter refuses: checks.ledger-controller runs it"]
fn train_swapped_for_a_link_after_pin_changes_only_what_was_pinned() {
    let (root, dir, _) = ledger();
    let train = dir.join("train");
    std::fs::create_dir(&train).unwrap();
    let lock = train.join("a.lock");
    std::fs::write(&lock, "").unwrap();
    burrow_test::permissions(&lock, 0o644);
    let kept = root.path().join("kept-lock");
    std::fs::hard_link(&lock, &kept).unwrap();
    let outside_dir = root.path().join("outside-dir");
    std::fs::create_dir(&outside_dir).unwrap();
    burrow_test::permissions(&outside_dir, 0o700);
    let outside_file = outside_dir.join("secret");
    std::fs::write(&outside_file, "secret").unwrap();
    burrow_test::permissions(&outside_file, 0o600);
    let (pinned, pins) = pin(&dir).unwrap().unwrap();
    // Move the real train aside and put a symlink to outside_dir in its place.
    std::fs::rename(&train, root.path().join("moved-train")).unwrap();
    symlink(&outside_dir, &train).unwrap();
    let mut said = Vec::new();
    assert!(
        !apply(
            &Access {
                owner: ME(),
                controller: Some(ME())
            },
            &pinned,
            &pins,
            &mut |l| said.push(l)
        ),
        "{said:?}"
    );
    assert_eq!(acl(&outside_dir, ACCESS), None);
    assert_eq!(acl(&outside_dir, DEFAULT), None);
    assert_eq!(acl(&outside_file, ACCESS), None);
    let old = acl(&kept, ACCESS).expect("the lock in the pinned train got the access");
    assert!(entries(&old).contains(&(USER, ME(), 6)));
}

#[test]
#[ignore = "sets ACLs, which a Nix build's seccomp filter refuses: checks.ledger-controller runs it"]
fn etags_renamed_to_train_is_never_opened() {
    let (_root, dir, _) = ledger();
    // etags as Conary makes it, under the directory's default entries,
    // with an answer in it, and the train either writer made.
    run(&dir, Some(ME()));
    std::fs::remove_dir(dir.join("etags")).unwrap();
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(dir.join("etags"))
        .unwrap();
    let answer = dir.join("etags/h1");
    std::fs::write(&answer, "etag").unwrap();
    burrow_test::permissions(&answer, 0o600);
    std::fs::create_dir(dir.join("train")).unwrap();
    std::fs::write(dir.join("train/a.lock"), "").unwrap();
    run(&dir, Some(ME()));
    assert!(
        acl(&dir.join("train"), DEFAULT).is_some(),
        "the real train is shared"
    );
    // The controller moves the real train aside and etags into its name.
    std::fs::rename(dir.join("train"), dir.join("aside")).unwrap();
    std::fs::rename(dir.join("etags"), dir.join("train")).unwrap();
    let answer = dir.join("train/h1");
    for pass in ["first", "second"] {
        run(&dir, Some(ME()));
        let train = dir.join("train");
        assert_eq!(
            acl(&train, ACCESS),
            None,
            "{pass}: etags under train's name"
        );
        assert_eq!(acl(&train, DEFAULT), None, "{pass}");
        assert_eq!(mode(&train), 0o700, "{pass}: still private");
        assert_eq!(
            acl(&answer, ACCESS),
            None,
            "{pass}: its answer names no one"
        );
        assert_eq!(mode(&answer), 0o600, "{pass}");
        // The real train, under another name, is an unshared directory.
        let aside = dir.join("aside");
        assert_eq!(acl(&aside, ACCESS), None, "{pass}: the train set aside");
        assert_eq!(acl(&aside, DEFAULT), None, "{pass}");
        assert_eq!(mode(&aside), 0o700, "{pass}: the train set aside closed");
        assert_eq!(acl(&aside.join("a.lock"), ACCESS), None, "{pass}");
    }
}

#[test]
#[ignore = "sets ACLs, which a Nix build's seccomp filter refuses: checks.ledger-controller runs it"]
fn a_private_train_stays_private_and_is_said() {
    let (_root, dir, _) = ledger();
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(dir.join("train"))
        .unwrap();
    let lock = dir.join("train/a.lock");
    std::fs::write(&lock, "").unwrap();
    burrow_test::permissions(&lock, 0o644);
    let (failed, lines) = said(&dir, Some(ME()));
    // Said, not failed: a failed run fails the switch that ran it.
    assert!(!failed, "{lines:?}");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("train: private to its owner"),
        "{lines:?}"
    );
    assert_eq!(acl(&dir.join("train"), ACCESS), None);
    assert_eq!(acl(&dir.join("train"), DEFAULT), None);
    assert_eq!(mode(&dir.join("train")), 0o700);
    assert_eq!(acl(&lock, ACCESS), None);
    // With no controller there's no one it keeps out.
    assert_eq!(said(&dir, None), (false, vec![]));
}

#[test]
fn unshared_directories_are_closed_without_acls() {
    let (_root, dir, _) = ledger();
    burrow_test::permissions(dir.join("etags"), 0o700);
    let top_x = dir.join("x");
    let top_y = top_x.join("y");
    std::fs::create_dir_all(&top_y).unwrap();
    burrow_test::permissions(&top_x, 0o755);
    std::fs::write(top_y.join("f"), "data").unwrap();
    let train = dir.join("train");
    let sub = train.join("sub");
    let nested = sub.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    burrow_test::permissions(&train, 0o755);
    burrow_test::permissions(&sub, 0o755);
    std::fs::write(nested.join("f"), "data").unwrap();

    run(&dir, None);

    assert_eq!(mode(&top_x), 0o700, "top-level unshared dir closed");
    assert_eq!(mode(&sub), 0o700, "subdir inside train closed");
    assert_eq!(mode(&train), 0o755, "train itself stays shared");
    assert_eq!(mode(&dir.join("etags")), 0o700, "etags stays 0700");
}

#[test]
#[ignore = "sets ACLs, which a Nix build's seccomp filter refuses: checks.ledger-controller runs it"]
fn unshared_directories_are_closed_so_nothing_below_stays_reachable() {
    let (_root, dir, _) = ledger();
    burrow_test::permissions(dir.join("etags"), 0o700);
    let train = dir.join("train");
    std::fs::create_dir(&train).unwrap();
    burrow_test::permissions(&train, 0o755);
    run(&dir, Some(FLOW));

    // The controller creates nested directories at the top level and under
    // train, each holding a file, inheriting the default ACLs naming FLOW.
    let top_x = dir.join("x");
    let top_y = top_x.join("y");
    std::fs::create_dir_all(&top_y).unwrap();
    std::fs::write(top_y.join("f"), "top").unwrap();
    let sub = train.join("sub");
    let nested = sub.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("f"), "nested").unwrap();
    assert!(acl(&top_x, ACCESS).is_some());
    assert!(acl(&top_y, ACCESS).is_some());
    assert!(acl(&sub, ACCESS).is_some());
    assert!(acl(&nested, ACCESS).is_some());

    // After a run with the controller moved: x and train/sub are the owner's
    // and 0700 with no ACL, so neither FLOW nor MOVED can reach below them,
    // without recursively walking y or nested.
    run(&dir, Some(MOVED));
    for closed in [&top_x, &sub] {
        assert_eq!(
            std::os::unix::fs::MetadataExt::uid(&std::fs::symlink_metadata(closed).unwrap()),
            ME(),
            "{closed:?}"
        );
        assert_eq!(mode(closed), 0o700, "{closed:?}");
        assert!(private(mode(closed)), "{closed:?}");
        assert_eq!(acl(closed, ACCESS), None, "{closed:?}");
        assert_eq!(acl(closed, DEFAULT), None, "{closed:?}");
    }
    assert!(
        acl(&top_y, ACCESS).is_some() && acl(&nested, ACCESS).is_some(),
        "closed at the boundary without walking deeper"
    );
    assert_eq!(mode(&dir.join("etags")), 0o700);
    assert_eq!(acl(&dir.join("etags"), ACCESS), None);

    // The new controller creates more nested dirs, then the controller is
    // turned off: those are closed too, while train stays 0755 with no ACL.
    let top_x2 = dir.join("x2");
    let top_y2 = top_x2.join("y2");
    std::fs::create_dir_all(&top_y2).unwrap();
    std::fs::write(top_y2.join("f"), "top2").unwrap();
    let sub2 = train.join("sub2");
    let nested2 = sub2.join("nested2");
    std::fs::create_dir_all(&nested2).unwrap();
    std::fs::write(nested2.join("f"), "nested2").unwrap();

    run(&dir, None);
    for closed in [&top_x, &sub, &top_x2, &sub2] {
        assert_eq!(
            std::os::unix::fs::MetadataExt::uid(&std::fs::symlink_metadata(closed).unwrap()),
            ME(),
            "{closed:?}"
        );
        assert_eq!(mode(closed), 0o700, "{closed:?}");
        assert_eq!(acl(closed, ACCESS), None, "{closed:?}");
        assert_eq!(acl(closed, DEFAULT), None, "{closed:?}");
    }
    assert_eq!(mode(&train), 0o755);
    assert_eq!(acl(&train, ACCESS), None);
    assert_eq!(acl(&train, DEFAULT), None);
    assert_eq!(mode(&dir.join("etags")), 0o700);
    assert_eq!(acl(&dir.join("etags"), ACCESS), None);
}

#[test]
fn all_conary_writable_and_private_dirs_follow_declared_layout() {
    let (_root, dir, _) = ledger();
    for d in conary_core::layout::WRITABLE_DIRS {
        let p = dir.join(d);
        if !p.exists() {
            std::fs::create_dir(&p).unwrap();
        }
        burrow_test::permissions(&p, 0o755);
        let child = p.join("item");
        std::fs::write(&child, "data").unwrap();
        burrow_test::permissions(&child, 0o644);
    }
    for d in conary_core::layout::PRIVATE_DIRS {
        let p = dir.join(d);
        if !p.exists() {
            std::fs::create_dir(&p).unwrap();
        }
        burrow_test::permissions(&p, 0o755);
        let child = p.join("entry");
        std::fs::write(&child, "private").unwrap();
        burrow_test::permissions(&child, 0o644);
    }
    run(&dir, None);
    for d in conary_core::layout::WRITABLE_DIRS {
        assert_eq!(mode(&dir.join(d)), 0o755, "writable dir {d} stays shared");
    }
    for d in conary_core::layout::PRIVATE_DIRS {
        assert_eq!(mode(&dir.join(d)), 0o700, "private dir {d} closed to 0700");
        assert_eq!(
            mode(&dir.join(d).join("entry")),
            0o600,
            "entry inside private dir {d} closed to 0600"
        );
    }
}

#[test]
#[ignore = "sets ACLs, which a Nix build's seccomp filter refuses: checks.ledger-controller runs it"]
fn writable_and_private_dirs_enforce_acls_across_conary_layout() {
    let (_root, dir, _) = ledger();
    for f in conary_core::layout::WRITABLE_FILES {
        let p = dir.join(f);
        std::fs::write(&p, f).unwrap();
        burrow_test::permissions(&p, 0o644);
    }
    for f in conary_core::layout::REPLACED_FILES {
        let p = dir.join(f);
        std::fs::write(&p, f).unwrap();
        burrow_test::permissions(&p, 0o644);
    }
    for d in conary_core::layout::WRITABLE_DIRS {
        let p = dir.join(d);
        std::fs::create_dir_all(&p).unwrap();
        burrow_test::permissions(&p, 0o755);
        let item = p.join("entry.json");
        std::fs::write(&item, "{}").unwrap();
        burrow_test::permissions(&item, 0o644);
    }
    for d in conary_core::layout::PRIVATE_DIRS {
        let p = dir.join(d);
        std::fs::create_dir_all(&p).unwrap();
        burrow_test::permissions(&p, 0o755);
        let item = p.join("secret.db");
        std::fs::write(&item, "db").unwrap();
        burrow_test::permissions(&item, 0o644);
    }
    run(&dir, Some(ME()));
    assert!(
        entries(&acl(&dir.join(conary_core::layout::KEY_FILE), ACCESS).unwrap()).contains(&(
            USER,
            ME(),
            4
        ))
    );
    for f in conary_core::layout::WRITABLE_FILES {
        assert!(
            entries(&acl(&dir.join(f), ACCESS).unwrap()).contains(&(USER, ME(), 6)),
            "{f}"
        );
    }
    for d in conary_core::layout::WRITABLE_DIRS {
        let p = dir.join(d);
        assert!(
            entries(&acl(&p, ACCESS).unwrap()).contains(&(USER, ME(), 7)),
            "{d}"
        );
        assert!(
            entries(&acl(&p, DEFAULT).unwrap()).contains(&(USER, ME(), 7)),
            "{d}"
        );
        assert!(
            entries(&acl(&p.join("entry.json"), ACCESS).unwrap()).contains(&(USER, ME(), 6)),
            "{d}/entry.json"
        );
    }
    for d in conary_core::layout::PRIVATE_DIRS {
        let p = dir.join(d);
        assert_eq!(acl(&p, ACCESS), None, "{d}");
        assert_eq!(acl(&p, DEFAULT), None, "{d}");
        assert_eq!(mode(&p), 0o700, "{d}");
        assert_eq!(acl(&p.join("secret.db"), ACCESS), None, "{d}/secret.db");
        assert_eq!(mode(&p.join("secret.db")), 0o600, "{d}/secret.db");
    }
}
