use std::io::Cursor;
use std::time::{Duration, SystemTime};

use super::*;

const A: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a";
const B: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b";
const C: &str = "/nix/store/cccccccccccccccccccccccccccccccc-c";

pub(crate) fn entry(path: &str, nar: &[u8]) -> Entry {
    Entry {
        path: path.into(),
        nar_hash: format!("sha256:{}", nix32(&Sha256::digest(nar))),
        nar_size: nar.len() as u64,
        references: vec![],
        deriver: None,
    }
}

/// The tests' key, as Nix writes a secret one.
pub(crate) fn secret() -> String {
    let seed = [7; 32];
    let public = SigningKey::from_bytes(&seed).verifying_key();
    format!(
        "test-1:{}",
        STANDARD.encode([&seed[..], public.as_bytes()].concat())
    )
}

pub(crate) fn key() -> Key {
    Key::parse(&secret()).unwrap()
}

fn store(max_size: u64) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store {
        dir: dir.path().into(),
        max_size,
    };
    store.init(&key()).unwrap();
    (dir, store)
}

fn up(store: &Store, nars: &[(&str, &[u8])]) -> Result<Uploaded, Stopped> {
    let manifest = Manifest {
        paths: nars.iter().map(|(p, n)| entry(p, n)).collect(),
    };
    let body: Vec<u8> = nars.iter().flat_map(|(_, n)| n.to_vec()).collect();
    store.upload(&manifest, &mut Cursor::new(body), &key())
}

#[test]
fn nix32_is_nixs_base32() {
    // `nix hash convert --to nix32` of the empty string's SHA-256.
    assert_eq!(
        nix32(&Sha256::digest(b"")),
        "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"
    );
}

#[test]
fn a_manifest_names_store_paths_once_with_nixs_hashes() {
    let ok = |m: Value| Manifest::parse(m.to_string().as_bytes());
    use serde_json::{Value, json};
    let e = json!({"path": A, "narHash": entry(A, b"x").nar_hash, "narSize": 1});
    assert!(ok(json!({"paths": [e]})).is_ok());
    for bad in [
        json!({"paths": [e, e]}),
        json!({"paths": [{"path": "/etc/passwd", "narHash": e["narHash"], "narSize": 1}]}),
        json!({"paths": [{"path": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-../x", "narHash": e["narHash"], "narSize": 1}]}),
        json!({"paths": [{"path": "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-a", "narHash": e["narHash"], "narSize": 1}]}),
        json!({"paths": [{"path": A, "narHash": "sha256-AAAA", "narSize": 1}]}),
        json!({"paths": [{"path": A, "narHash": e["narHash"], "narSize": 1, "references": ["/tmp/x"]}]}),
        json!({"paths": [{"path": A, "narHash": e["narHash"], "narSize": 1, "url": "x"}]}),
    ] {
        assert!(ok(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn a_key_reads_as_nix_writes_it_and_is_made_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key");
    let made = Key::open_or_make(&path, "remi-1").unwrap();
    let again = Key::open_or_make(&path, "remi-1").unwrap();
    assert_eq!(made.public(), again.public());
    assert!(made.public().starts_with("remi-1:"));
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(Key::parse("remi-1:AAAA").is_err());
}

#[test]
fn an_upload_writes_each_nar_and_its_signed_narinfo_once() {
    let (_d, store) = store(u64::MAX);
    let got = up(&store, &[(A, b"aaa"), (B, b"bbbb")]).unwrap();
    assert_eq!(got.written, [A, B]);
    let info =
        fs::read_to_string(store.dir.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.narinfo")).unwrap();
    assert!(
        info.contains(&format!(
            "StorePath: {A}\nURL: nar/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.nar\n"
        )),
        "{info}"
    );
    assert!(info.contains("\nSig: test-1:"), "{info}");
    assert_eq!(
        fs::read(store.dir.join("nar/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.nar")).unwrap(),
        b"aaa"
    );
    // Everything it serves, nginx can read.
    use std::os::unix::fs::PermissionsExt as _;
    for f in [
        "nar/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.nar",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.narinfo",
    ] {
        let mode = fs::metadata(store.dir.join(f))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644, "{f}");
    }
    // Again: read and let go, nothing written twice.
    let again = up(&store, &[(A, b"aaa"), (C, b"c")]).unwrap();
    assert_eq!(
        (again.written, again.skipped),
        (vec![C.to_owned()], vec![A.to_owned()])
    );
}

#[test]
fn a_nar_that_isnt_the_manifests_is_never_written() {
    let (_d, store) = store(u64::MAX);
    let manifest = Manifest {
        paths: vec![entry(A, b"aaa"), entry(B, b"bbb")],
    };
    let err = store
        .upload(&manifest, &mut Cursor::new(b"aaaBBB".to_vec()), &key())
        .unwrap_err();
    let Stopped::Mismatch { path, done } = err else {
        panic!("{err}")
    };
    assert_eq!((path.as_str(), done.written), (B, vec![A.to_owned()]));
    assert!(!store.has(B));
    assert!(fs::read_dir(store.dir.join("nar")).unwrap().count() == 1);
    // Short of a NAR, or past the last one, the body isn't the manifest's.
    let (_d, store) = store_with(u64::MAX);
    for body in [&b"aaabb"[..], &b"aaabbbX"[..]] {
        let err = store
            .upload(&manifest, &mut Cursor::new(body.to_vec()), &key())
            .unwrap_err();
        assert!(matches!(err, Stopped::Short { .. }), "{err}");
    }
}

fn store_with(max: u64) -> (tempfile::TempDir, Store) {
    store(max)
}

/// Says nginx served `path`'s NAR `ago` seconds ago.
fn fetched(store: &Store, path: &str, ago: u64) {
    let f = store
        .dir
        .join("fetched")
        .join(format!("{}.nar", hash_part(path).unwrap()));
    fs::write(&f, "\n").unwrap();
    File::options()
        .write(true)
        .open(&f)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(ago))
        .unwrap();
}

#[test]
fn past_its_cap_the_store_drops_what_was_fetched_longest_ago() {
    let (_d, store) = store(u64::MAX);
    up(&store, &[(A, &[b'a'; 1000]), (B, &[b'b'; 1000])]).unwrap();
    let one = fs::metadata(store.dir.join("nar/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.nar"))
        .unwrap()
        .len()
        + fs::metadata(store.dir.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.narinfo"))
            .unwrap()
            .len();
    // A was written first but fetched since; B was fetched longer ago.
    fetched(&store, A, 10);
    fetched(&store, B, 100);
    let store = Store {
        max_size: 2 * one + 10,
        ..store
    };
    let got = up(&store, &[(C, &[b'c'; 1000])]).unwrap();
    assert_eq!(got.dropped, [B]);
    assert!(store.has(A) && store.has(C) && !store.has(B));
    assert!(
        !store
            .dir
            .join("nar/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.nar")
            .exists()
    );
    assert!(
        !store
            .dir
            .join("fetched/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.nar")
            .exists()
    );
    // Dropped, it's written again by the next run that has it, and what's
    // gone longest unfetched goes instead.
    fetched(&store, C, 5);
    let again = up(&store, &[(B, &[b'b'; 1000])]).unwrap();
    assert_eq!(
        (again.written, again.dropped),
        (vec![B.to_owned()], vec![A.to_owned()])
    );
}

#[test]
fn a_paths_signature_is_of_its_references_as_nix_prints_them() {
    // Sorted, each once, whatever order the manifest sent them in: what
    // Nix's fingerprint holds, or the signature never verifies.
    let mut sorted = entry(C, b"c");
    sorted.references = vec![A.into(), B.into()];
    let mut sent = sorted.clone();
    sent.references = vec![B.into(), A.into(), B.into()];
    assert_eq!(key().sign(&sent), key().sign(&sorted));
}

/// Says nothing has written `path` for `secs`.
fn age(path: &Path, secs: u64) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(secs))
        .unwrap();
}

/// The size of what the store holds of `path`: its NAR and narinfo.
fn held(store: &Store, path: &str) -> u64 {
    let hash = hash_part(path).unwrap();
    fs::metadata(store.dir.join(format!("nar/{hash}.nar")))
        .unwrap()
        .len()
        + fs::metadata(store.dir.join(format!("{hash}.narinfo")))
            .unwrap()
            .len()
}

#[test]
fn what_no_upload_finished_is_counted_then_removed_once_its_old() {
    let (_d, store) = store(u64::MAX);
    up(&store, &[(A, &[b'a'; 1000])]).unwrap();
    let one = held(&store, A);
    // What uploads killed midway leave, as a kill does (an upload's error
    // drops its temporary file, a kill never runs that): a NAR half
    // written in tmp/, a narinfo half written beside the others, and a NAR
    // whose narinfo was never written. A narinfo whose NAR is gone, and a
    // fetch of a NAR the store doesn't hold.
    let d = &store.dir.clone();
    let leftovers = [
        (d.join("tmp/.tmpAbC123"), vec![0; 1000]),
        (d.join(".tmpXyZ789"), vec![0; 100]),
        (
            d.join("nar/dddddddddddddddddddddddddddddddd.nar"),
            vec![b'd'; 1000],
        ),
        (
            d.join("ffffffffffffffffffffffffffffffff.narinfo"),
            b"StorePath: /nix/store/ffffffffffffffffffffffffffffffff-f\n".to_vec(),
        ),
        (
            d.join("fetched/gggggggggggggggggggggggggggggggg.nar"),
            b"-\n".to_vec(),
        ),
    ];
    let mut left = 0;
    for (f, bytes) in &leftovers {
        fs::write(f, bytes).unwrap();
        left += bytes.len() as u64;
    }
    // What isn't of the store's shapes is never the store's to remove.
    let others = [
        d.join("README"),
        d.join("nar/notes.txt"),
        d.join("tmp/keep"),
        d.join("nar/hhhh.nar"),
    ];
    for f in &others {
        fs::write(f, "x").unwrap();
    }

    // Too new to tell from an upload's: kept, but counted, so what's held
    // with them is past the cap, and a whole path goes.
    let store = Store {
        max_size: one + left - 1,
        ..store
    };
    assert_eq!(store.prune().unwrap(), [A]);
    for (f, _) in &leftovers {
        assert!(f.exists(), "{}", f.display());
    }

    // Once they're old, the next upload removes them before it writes,
    // even one that then fails, and what one writes after fits.
    for (f, _) in &leftovers {
        age(f, LEFTOVER_AGE.as_secs() + 60);
    }
    let short = Manifest {
        paths: vec![entry(C, b"ccc")],
    };
    let err = store
        .upload(&short, &mut Cursor::new(b"cc".to_vec()), &key())
        .unwrap_err();
    assert!(matches!(err, Stopped::Short { .. }), "{err}");
    for (f, _) in &leftovers {
        assert!(!f.exists(), "{}", f.display());
    }
    let got = up(&store, &[(B, &[b'b'; 1000])]).unwrap();
    assert_eq!((got.written, got.dropped), (vec![B.to_owned()], vec![]));
    for f in others.iter().chain(&[
        d.join("tmp/lock"),
        d.join("nix-cache-info"),
        d.join("public-key"),
    ]) {
        assert!(f.exists(), "{}", f.display());
    }
    assert!(store.has(B));
}

/// A body that stops after `first` until `go`, as a client slow to send
/// the rest does.
struct Gate(std::sync::mpsc::Receiver<()>);

impl Read for Gate {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        let _ = self.0.recv();
        Ok(0)
    }
}

#[test]
fn an_upload_under_way_is_never_swept() {
    let (_d, store) = store(u64::MAX);
    let a = [b'a'; 3000];
    let manifest = Manifest {
        paths: vec![entry(A, &a)],
    };
    let (go, wait) = std::sync::mpsc::channel();
    let tmp = store.dir.join("tmp");
    std::thread::scope(|s| {
        let first = s.spawn(|| {
            let mut body = Cursor::new(a[..1000].to_vec())
                .chain(Gate(wait))
                .chain(Cursor::new(a[1000..].to_vec()));
            store.upload(&manifest, &mut body, &key())
        });
        // Its NAR, half written, made to look as old as any leftover.
        let until = std::time::Instant::now() + Duration::from_secs(10);
        let half = loop {
            let found = fs::read_dir(&tmp)
                .unwrap()
                .flatten()
                .find(|e| e.file_name().to_string_lossy().starts_with(".tmp"));
            if let Some(f) = found {
                break f.path();
            }
            assert!(std::time::Instant::now() < until, "no upload began");
            std::thread::sleep(Duration::from_millis(10));
        };
        age(&half, LEFTOVER_AGE.as_secs() + 60);
        // Another upload waits on the store's lock, so it sweeps nothing
        // while this one holds it.
        let second = s.spawn(|| up(&store, &[(B, b"bbb")]));
        std::thread::sleep(Duration::from_millis(300));
        // Said after the first goes on, so a failure here never leaves it
        // waiting.
        let kept = half.exists();
        go.send(()).unwrap();
        let (first, second) = (first.join().unwrap(), second.join().unwrap());
        assert!(kept, "an upload under way lost its NAR");
        assert_eq!(first.unwrap().written, [A]);
        assert_eq!(second.unwrap().written, [B]);
    });
    assert_eq!(
        fs::read(store.dir.join("nar/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.nar")).unwrap(),
        a
    );
}

#[test]
fn a_narinfo_that_doesnt_read_is_still_dropped_by_its_name() {
    let (_d, store) = store(u64::MAX);
    up(&store, &[(A, b"aaa"), (B, b"bbb")]).unwrap();
    fetched(&store, B, 10);
    fetched(&store, A, 100);
    let info = store.dir.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.narinfo");
    fs::write(&info, [0xff, 0xfe]).unwrap();
    let store = Store {
        max_size: held(&store, B),
        ..store
    };
    assert_eq!(store.prune().unwrap(), ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]);
    assert!(!info.exists() && store.has(B));
}
