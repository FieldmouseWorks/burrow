//! A judgment's fetch on a repo's first use, from requests at once, with
//! real git: the producer's mirror is made once and every request gets its
//! head and base in it (burrow-producer's `mirror`).
use super::look::repo;
use super::world::world;
use super::{REPO, config};
use std::sync::Barrier;
use std::thread;

#[test]
fn first_use_from_many_requests_at_once_gets_every_one_its_head_and_base() {
    let mut failed = Vec::new();
    for round in 0..10 {
        let dir = tempfile::tempdir().unwrap();
        let w = world();
        repo(dir.path(), &w);
        // The repo's first request: no mirror yet.
        std::fs::remove_dir_all(dir.path().join("state/git")).unwrap();
        let (head, base) = w.with(|p| (p.head.clone(), p.base_sha.clone()));
        let cfg = config(dir.path());
        let at_once = Barrier::new(8);
        let got: Vec<_> = thread::scope(|s| {
            let asks: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        at_once.wait();
                        cfg.fetch(REPO, &head, &base, &|| false)
                    })
                })
                .collect();
            asks.into_iter().map(|a| a.join().unwrap()).collect()
        });
        let trees: Vec<String> = got
            .into_iter()
            .filter_map(|r| {
                r.map_err(|e| failed.push(format!("round {round}: {e}")))
                    .ok()
            })
            .map(|(_lease, tree)| tree)
            .collect();
        assert!(
            trees.windows(2).all(|t| t[0] == t[1]),
            "round {round}: {trees:?}"
        );
    }
    assert!(
        failed.is_empty(),
        "{} of 80 failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}
