//! The outputs the gate checks, as nix flake check checks them, and what it
//! evaluates and builds of them.

use std::fs;

use super::{EVERY, Gate, Run};

/// How many evaluations the gate said it runs side by side.
fn side(out: &str) -> usize {
    out.lines()
        .find_map(|l| {
            l.strip_prefix("6 outputs to evaluate, ")?
                .strip_suffix(" side by side")
        })
        .unwrap_or_else(|| panic!("no count: {out}"))
        .parse()
        .unwrap()
}

/// Every derivation in nix processes of four at most, kept until built,
/// then only the checks built.
#[test]
fn every_derivation_four_to_an_evaluation() {
    let g = Gate::new();
    let r = g.run(
        &g.flake(EVERY),
        Run {
            skip: "vm",
            ..Run::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.out);
    // One plan, then the six derivations in two evaluations, each said in
    // the plan's order.
    assert_eq!(r.calls[0], "eval plan", "{:?}", r.calls);
    let mut batches = r.batches();
    batches.sort_unstable();
    assert_eq!(batches, ["0 1 2 3", "4 5"], "{:?}", r.calls);
    let want: Vec<String> = (0..6).map(|i| format!("eval entry {i}")).collect();
    assert_eq!(r.evaluated(), want, "{:?}", r.calls);
    assert_eq!(r.entries().len(), 6, "{:?}", r.calls);
    assert!(
        r.out.contains("6 outputs to evaluate, ")
            && r.out.contains("2 evaluations, of 4 outputs at most each"),
        "{}",
        r.out
    );
    let system = &g.system;
    let said: Vec<&str> = r
        .out
        .lines()
        .filter_map(|l| l.strip_prefix("evaluating "))
        .collect();
    assert_eq!(
        said,
        [
            format!("checks.{system}.a"),
            format!("checks.{system}.vm"),
            format!("packages.{system}.p"),
            format!("devShells.{system}.default"),
            format!("formatter.{system}"),
            "nixosConfigurations.box".to_owned(),
        ],
        "{}",
        r.out
    );
    // What it builds is the derivation the evaluation gave, outputs and all.
    let b = r.build();
    assert!(
        b.starts_with("build -L --no-link --keep-going /nix/store/") && b.ends_with("-a.drv^*"),
        "{b}"
    );
    assert!(!b.contains("-vm.drv") && !b.contains("-p.drv"), "{b}");
    assert!(
        r.out.contains(&format!("not building checks.{system}.vm")),
        "{}",
        r.out
    );
}

/// The outputs are evaluated side by side, as many at once as the step says
/// it takes, and no more: an unseen flake probes its first output alone to
/// learn its peak (#1681), and once learned runs all outputs side by side.
/// Each output is a nix of its own here (`BURROW_EVAL_BATCH=1`), so there
/// are six to admit, not one batch.
#[test]
fn outputs_are_evaluated_side_by_side() {
    let g = Gate::new();
    let flake = g.flake(EVERY);
    let state = g.s.join("eval-state");
    fs::create_dir_all(&state).unwrap();
    let meminfo = g.s.join("meminfo");
    fs::write(
        &meminfo,
        format!("MemTotal: {FREE_KB} kB\nMemAvailable: {FREE_KB} kB\n"),
    )
    .unwrap();
    let proc = g.s.join("proc");
    fs::create_dir_all(&proc).unwrap();
    let env = [
        ("EVAL_OVERLAP", "1"),
        ("BURROW_EVAL_BATCH", "1"),
        ("BURROW_EVAL_STATE_DIR", state.to_str().unwrap()),
        ("BURROW_EVAL_KEY", "outputs-side-by-side"),
        ("MEMINFO", meminfo.to_str().unwrap()),
        ("CGROUP_PROC", proc.to_str().unwrap()),
    ];
    let cold = g.run(
        &flake,
        Run {
            skip: "vm",
            env: &env,
            ..Run::default()
        },
    );
    assert_eq!(cold.code, 0, "{}", cold.out);
    let cold_most = super::lines(&g.s.join("nix.log.overlap"))
        .iter()
        .map(|n| n.trim().parse::<usize>().unwrap())
        .max();
    assert_eq!(cold_most, Some(side(&cold.out).min(5)), "{}", cold.out);

    // Second run on the same learned key runs all outputs side by side.
    let warm = g.run(
        &flake,
        Run {
            skip: "vm",
            env: &env,
            ..Run::default()
        },
    );
    assert_eq!(warm.code, 0, "{}", warm.out);
    let warm_most = super::lines(&g.s.join("nix.log.overlap"))
        .iter()
        .map(|n| n.trim().parse::<usize>().unwrap())
        .max();
    assert_eq!(warm_most, Some(side(&warm.out).min(6)), "{}", warm.out);
}

/// In a heavy slot (HEAVY_SLOT set), as a job's local run is, or on a
/// self-hosted runner (RUNNER_ENVIRONMENT), one at a time, however much the
/// machine has free: other runs grow into that room (#1681), and two of
/// burrow's NixOS checks side by side hold 40G and more. On GitHub's own
/// runners, or with neither, as many as memory and cores give. Each run's
/// machine has [`FREE_KB`] free and no cgroup limit, so the runs compare
/// one figure, not what the machine or the job has free at each moment.
/// Each output is a nix of its own (`BURROW_EVAL_BATCH=1`).
#[test]
fn a_gate_sharing_its_machine_runs_one_at_a_time() {
    let run = |env: &[(&str, &str)]| {
        let g = Gate::new();
        let meminfo = g.s.join("meminfo");
        fs::write(
            &meminfo,
            format!("MemTotal: {FREE_KB} kB\nMemAvailable: {FREE_KB} kB\n"),
        )
        .unwrap();
        // No cgroups: a stand-in /proc/self without them, so no job's limit
        // moves the figure either.
        let proc = g.s.join("proc");
        fs::create_dir_all(&proc).unwrap();
        let env = [
            env,
            &[
                ("EVAL_OVERLAP", "1"),
                ("BURROW_EVAL_BATCH", "1"),
                ("MEMINFO", meminfo.to_str().unwrap()),
                ("CGROUP_PROC", proc.to_str().unwrap()),
            ],
        ]
        .concat();
        let r = g.run(
            &g.flake(EVERY),
            Run {
                skip: "vm",
                env: &env,
                ..Run::default()
            },
        );
        assert_eq!(r.code, 0, "{env:?}: {}", r.out);
        let most = super::lines(&g.s.join("nix.log.overlap"))
            .iter()
            .map(|n| n.trim().parse::<usize>().unwrap())
            .max()
            .unwrap();
        (side(&r.out), most, r.out)
    };
    let (alone, _, out) = run(&[]);
    for env in [
        ("HEAVY_SLOT", "1"),
        ("HEAVY_SLOT", "all"),
        ("RUNNER_ENVIRONMENT", "self-hosted"),
    ] {
        let (side, most, out2) = run(&[env]);
        assert_eq!(side, alone.min(1), "{env:?}: {out}\n{out2}");
        assert!(most <= 1, "{env:?}: {most} at once: {out2}");
    }
    // GitHub's own runners stay uncapped: as many as memory and cores give.
    let (hosted, _, out2) = run(&[("RUNNER_ENVIRONMENT", "github-hosted")]);
    assert_eq!(hosted, alone, "{out}\n{out2}");
}

fn track_overlap_nix(
    g: &Gate,
    active_dir: &std::path::Path,
    overlap_log: &std::path::Path,
) -> String {
    let wrap = g.s.join("track");
    fs::create_dir_all(&wrap).unwrap();
    crate::harness::executable(
        &wrap.join("nix"),
        &format!(
            r#"if [ "$1" = eval ]; then
  case "$*" in *"; indices = [ "*)
    t="{active}/$$.$RANDOM"
    : > "$t"
    n=$(ls -1 "{active}" | wc -l | tr -d ' ')
    echo "$n" >> "{log}"
    sleep 0.6
    rm -f "$t"
    ;;
  esac
fi
exec "{real}" "$@"
"#,
            active = active_dir.display(),
            log = overlap_log.display(),
            real = g.s.join("bin/nix").display()
        ),
    );
    format!("{}:{}", wrap.display(), g.s.path_var())
}

/// Two concurrent gate processes sharing one `BURROW_EVAL_STATE_DIR` draw from
/// one machine reservation count and together never exceed what fits (#1681),
/// each output a nix of its own (`BURROW_EVAL_BATCH=1`).
#[test]
fn two_concurrent_gates_share_one_reservation_dir() {
    let shared = tempfile::tempdir().unwrap();
    let state = shared.path().join("eval-state");
    fs::create_dir_all(&state).unwrap();
    let peak_6g: i128 = 6i128 << 30;
    fs::write(
        state.join("peaks.json"),
        serde_json::json!({
            "peaks": {
                "shared-gate:apart": { "recent": [peak_6g], "max": peak_6g, "updated_ms": 1 }
            }
        })
        .to_string(),
    )
    .unwrap();
    // 18 GiB machine with 6 GiB expected peak and 2 GiB headroom: at most 2
    // evaluations fit across the whole machine ((18 - 2) / 6 = 2).
    let meminfo = shared.path().join("meminfo");
    let kb_18g: u64 = 18 << 20;
    fs::write(
        &meminfo,
        format!("MemTotal: {kb_18g} kB\nMemAvailable: {kb_18g} kB\n"),
    )
    .unwrap();
    let proc = shared.path().join("proc");
    let active_dir = shared.path().join("active");
    fs::create_dir_all(&proc).unwrap();
    fs::create_dir_all(&active_dir).unwrap();
    let overlap_log = shared.path().join("combined.overlap");

    let (g1, g2) = (Gate::new(), Gate::new());
    let (f1, f2) = (g1.flake(EVERY), g2.flake(EVERY));
    let (p1, p2) = (
        track_overlap_nix(&g1, &active_dir, &overlap_log),
        track_overlap_nix(&g2, &active_dir, &overlap_log),
    );

    let (r1, r2) = std::thread::scope(|s| {
        let state_s = state.to_str().unwrap();
        let mem_s = meminfo.to_str().unwrap();
        let proc_s = proc.to_str().unwrap();
        let run_one = |g: Gate, f: std::path::PathBuf, p: String| {
            let env = [
                ("PATH", p.as_str()),
                ("BURROW_EVAL_STATE_DIR", state_s),
                ("BURROW_EVAL_KEY", "shared-gate"),
                ("BURROW_EVAL_BATCH", "1"),
                ("MEMINFO", mem_s),
                ("CGROUP_PROC", proc_s),
            ];
            g.run(
                &f,
                Run {
                    skip: "vm",
                    env: &env,
                    ..Run::default()
                },
            )
        };
        let h1 = s.spawn(move || run_one(g1, f1, p1));
        let h2 = s.spawn(move || run_one(g2, f2, p2));
        (h1.join().unwrap(), h2.join().unwrap())
    });
    assert_eq!(r1.code, 0, "{}", r1.out);
    assert_eq!(r2.code, 0, "{}", r2.out);
    let most = super::lines(&overlap_log)
        .iter()
        .map(|n| n.trim().parse::<usize>().unwrap())
        .max()
        .unwrap();
    assert!(
        most <= 2,
        "two concurrent gates ran {most} evaluations at once on an 18 GiB machine at 6 GiB/eval"
    );
}

/// What the machine has free in [`under`]'s runs, as MEMINFO gives it: so
/// what a limit leaves is compared with a fixed figure, not with what the
/// machine has free at that moment, which other runs move.
const FREE_KB: u64 = 64 << 20;

/// What the gate makes of a stand-in for its job's cgroups: CGROUP is
/// /proc/self/cgroup (None, one that can't be read: a directory), MOUNTS
/// /proc/self/mountinfo with `{mnt}` for where the stand-in mounts are, and
/// FILES each cgroup file there by its path under them (one ending in `/`,
/// a file that can't be read: a directory, which even root can't), on a
/// machine with [`FREE_KB`] free. What it said, and how many it ran side by
/// side.
fn under(cgroup: Option<&str>, mounts: &str, files: &[(String, String)]) -> (String, usize) {
    let g = Gate::new();
    let proc = g.s.join("proc");
    let mnt = g.s.join("mnt");
    fs::create_dir_all(&proc).unwrap();
    match cgroup {
        Some(cgroup) => fs::write(proc.join("cgroup"), cgroup).unwrap(),
        None => fs::create_dir(proc.join("cgroup")).unwrap(),
    }
    fs::write(
        proc.join("meminfo"),
        format!("MemTotal: {FREE_KB} kB\nMemAvailable: {FREE_KB} kB\n"),
    )
    .unwrap();
    fs::write(
        proc.join("mountinfo"),
        mounts.replace("{mnt}", mnt.to_str().unwrap()),
    )
    .unwrap();
    for (path, text) in files {
        if path.ends_with('/') {
            fs::create_dir_all(mnt.join(path)).unwrap();
            continue;
        }
        let path = mnt.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let r = g.run(
        &g.flake(EVERY),
        Run {
            skip: "vm",
            env: &[
                ("CGROUP_PROC", proc.to_str().unwrap()),
                ("MEMINFO", proc.join("meminfo").to_str().unwrap()),
            ],
            ..Run::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.out);
    let side = side(&r.out);
    (r.out, side)
}

/// A limit of 3G on the cgroup in DIR, which holds 2G, 1G of it inactive
/// page cache: 2G left, room for one evaluation. v1's files when V1.
fn limit(dir: &str, v1: bool) -> Vec<(String, String)> {
    let (max, held, cache) = if v1 {
        (
            "memory.limit_in_bytes",
            "memory.usage_in_bytes",
            "total_inactive_file",
        )
    } else {
        ("memory.max", "memory.current", "inactive_file")
    };
    vec![
        (format!("{dir}/{max}"), format!("{}\n", 3u64 << 30)),
        (format!("{dir}/{held}"), format!("{}\n", 2u64 << 30)),
        (
            format!("{dir}/memory.stat"),
            format!("anon 1073741824\nactive_file 0\n{cache} {}\n", 1u64 << 30),
        ),
    ]
}

/// No limit on the cgroup in DIR: v2's "max", v1's largest number.
fn no_limit(dir: &str, v1: bool) -> (String, String) {
    if v1 {
        (
            format!("{dir}/memory.limit_in_bytes"),
            "9223372036854771712\n".to_owned(),
        )
    } else {
        (format!("{dir}/memory.max"), "max\n".to_owned())
    }
}

/// Under a memory limit, only as many side by side as it leaves room for,
/// however much the machine has free, wherever the limit is: on a cgroup
/// above the job's, on the job's own under a mount of a subtree of the
/// hierarchy, under v1's memory controller mounted with others. Each leaves
/// 2G, so one at a time.
#[test]
fn side_by_side_stays_within_the_jobs_memory_limit() {
    let v2 = "36 24 0:31 / {mnt}/v2 rw,nosuid shared:9 - cgroup2 cgroup2 rw,nsdelegate\n";
    let cases = [
        (
            "a cgroup above the job's",
            "0::/user.slice/job.service\n",
            v2.to_owned(),
            [
                vec![no_limit("v2/user.slice/job.service", false)],
                limit("v2/user.slice", false),
            ]
            .concat(),
        ),
        (
            "the job's own, its hierarchy mounted from a cgroup above it",
            "0::/docker/abc/job\n",
            "36 24 0:31 /docker/abc {mnt}/sub rw - cgroup2 cgroup2 rw\n".to_owned(),
            [vec![no_limit("sub", false)], limit("sub/job", false)].concat(),
        ),
        (
            "v1's, its memory controller mounted with others",
            "0::/\n12:cpu,cpuacct,memory:/a/b\n1:name=systemd:/a/b\n",
            format!(
                "{v2}38 24 0:33 / {{mnt}}/cpu,memory rw,relatime shared:12 - cgroup cgroup rw,cpu,cpuacct,memory\n"
            )
            .replace("{mnt}/v2", "{mnt}/unified"),
            [vec![no_limit("cpu,memory/a/b", true)], limit("cpu,memory/a", true)].concat(),
        ),
        (
            "a cgroup above the container's, seen through a later mount of the whole hierarchy",
            "0::/docker/abc/job\n",
            "36 24 0:31 /docker/abc {mnt}/sub rw - cgroup2 cgroup2 rw\n\
             37 24 0:31 / {mnt}/full rw - cgroup2 cgroup2 rw\n"
                .to_owned(),
            [
                vec![
                    no_limit("sub/job", false),
                    no_limit("full/docker/abc/job", false),
                ],
                limit("full/docker", false),
            ]
            .concat(),
        ),
        (
            "the job's own, its hierarchy mounted where the path has a space",
            "0::/job\n",
            "36 24 0:31 / {mnt}/with\\040space rw - cgroup2 cgroup2 rw\n".to_owned(),
            limit("with space/job", false),
        ),
    ];
    for (what, cgroup, mounts, files) in cases {
        let (out, side) = under(Some(cgroup), &mounts, &files);
        assert_eq!(side, 1, "{what}: {out}");
        // By the limit it found, not for want of one.
        assert!(!out.contains("memory limit is unknown"), "{what}: {out}");
    }
}

/// A limit the gate can't read is unknown, so it runs one evaluation at a
/// time and says why: no mount shows the job's cgroup, the cgroup isn't
/// where its mount says, one with a limit doesn't say what it holds (or
/// what it says can't be read), its cgroups can't be read, or a limit's
/// file is there but doesn't read as one.
#[test]
fn an_unknown_limit_takes_one_at_a_time() {
    let v2 = "36 24 0:31 / {mnt}/v2 rw - cgroup2 cgroup2 rw\n";
    let cases = [
        (
            "isn't mounted here",
            Some("0::/job\n"),
            "22 1 0:5 / /proc rw - proc proc rw\n",
            vec![],
        ),
        (
            "isn't at",
            Some("0::/gone\n"),
            v2,
            vec![no_limit("v2", false)],
        ),
        (
            "doesn't say what it holds",
            Some("0::/job\n"),
            v2,
            vec![("v2/job/memory.max".to_owned(), format!("{}\n", 3u64 << 30))],
        ),
        ("couldn't be read", None, v2, vec![]),
        (
            "memory.max can't be read",
            Some("0::/job\n"),
            v2,
            vec![("v2/job/memory.max/".to_owned(), String::new())],
        ),
        (
            "memory.max can't be read",
            Some("0::/job\n"),
            v2,
            vec![("v2/job/memory.max".to_owned(), "lots\n".to_owned())],
        ),
        (
            "doesn't say what it holds",
            Some("0::/job\n"),
            v2,
            [
                limit("v2/job", false),
                vec![("v2/job/memory.current/".to_owned(), String::new())],
            ]
            .concat()
            .into_iter()
            .filter(|(p, _)| p != "v2/job/memory.current")
            .collect(),
        ),
    ];
    for (why, cgroup, mounts, files) in cases {
        let (out, side) = under(cgroup, mounts, &files);
        assert_eq!(side, 1, "{why}: {out}");
        assert!(
            out.contains("memory limit is unknown") && out.contains(why),
            "{why}: {out}"
        );
    }
}

/// Malformed plan JSON fails the gate before evaluating any outputs, rather
/// than leaving nothing to evaluate.
#[test]
fn a_failing_list_of_the_legs_outputs_fails_it() {
    let g = Gate::new();
    let wrapped = g.s.join("badplan");
    fs::create_dir(&wrapped).unwrap();
    crate::harness::executable(
        &wrapped.join("nix"),
        &format!(
            "if [ \"$1\" = eval ]; then\n  case \"$*\" in *'indices = '*) ;; *'{{ system = \"'*) echo 'not json'; exit 0 ;; esac\nfi\nexec {} \"$@\"\n",
            g.s.join("bin/nix").display()
        ),
    );
    let path = format!("{}:{}", wrapped.display(), g.s.path_var());
    let r = g.run(
        &g.flake(EVERY),
        Run {
            skip: "vm",
            env: &[("PATH", &path)],
            ..Run::default()
        },
    );
    assert!(r.code != 0, "{}", r.out);
    assert!(!r.out.contains("outputs to evaluate"), "{}", r.out);
}

/// Limits that leave room for more than the machine has free change
/// nothing: as many side by side as with no cgroups at all.
#[test]
fn a_roomy_limit_leaves_the_machines_share() {
    let (out, alone) = under(Some(""), "", &[]);
    let big = 1u64 << 50;
    let (out2, side) = under(
        Some("0::/job\n"),
        "36 24 0:31 / {mnt}/v2 rw - cgroup2 cgroup2 rw\n",
        &[
            ("v2/job/memory.max".to_owned(), format!("{big}\n")),
            ("v2/job/memory.current".to_owned(), "0\n".to_owned()),
            (
                "v2/job/memory.stat".to_owned(),
                "inactive_file 0\n".to_owned(),
            ),
        ],
    );
    assert_eq!(side, alone, "{out}\n{out2}");
}

#[test]
fn a_failing_check_fails_it() {
    let g = Gate::new();
    let r = g.run(
        &g.flake(EVERY),
        Run {
            build_fail: "-a.drv",
            ..Run::default()
        },
    );
    assert!(r.code != 0 && !r.builds().is_empty(), "{}", r.out);
}

/// A check that doesn't evaluate fails planning once the rest are evaluated,
/// and builds nothing. Its batch fails as a whole, and is halved until the
/// check that fails is alone and the rest evaluated without it.
#[test]
fn a_check_that_doesnt_evaluate_fails_it() {
    let g = Gate::new();
    let r = g.apart(&g.flake(
        r#"{
      checks.${system} = { a = drv "a"; broken = throw "broken check"; };
      packages.${system}.p = drv "p";
    }"#,
    ));
    assert!(r.fails_with("broken check"), "{}", r.out);
    assert!(
        r.out
            .contains(&format!("evaluation of checks.{}.broken failed", g.system)),
        "{}",
        r.out
    );
    let mut batches = r.batches();
    batches.sort_unstable();
    assert_eq!(batches, ["0", "0 1 2", "1", "1 2", "2"], "{:?}", r.calls);
    assert!(r.builds().is_empty(), "{:?}", r.calls);
}

/// A batch evaluates under a heap cap, what one evaluation is admitted for,
/// so a batch of heavy outputs fails as nix runs out of it rather than
/// running the job's memory out; its outputs are evaluated apart, with no
/// cap, and the gate passes (one that fails otherwise is halved, as in
/// `a_check_that_doesnt_evaluate_fails_it`). Here two fit, four don't.
#[test]
fn a_batch_past_its_heap_is_evaluated_apart() {
    let g = Gate::new();
    let r = g.run(
        &g.flake(EVERY),
        Run {
            skip: "vm",
            env: &[("EVAL_HEAP", "2")],
            ..Run::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.out);
    // Four past the heap, then each alone; the last two fit at once.
    let mut batches = r.batches();
    batches.sort_unstable();
    assert_eq!(
        batches,
        ["0", "0 1 2 3", "1", "2", "3", "4 5"],
        "{:?}",
        r.calls
    );
    let cap = (4_i64 << 30).to_string();
    let heap = super::lines(&g.s.join("nix.log.heap"));
    assert_eq!(heap.len(), 6, "{heap:?}");
    for line in &heap {
        let (got, what) = line.split_once(" entries ").unwrap();
        let want = if what.contains(' ') {
            cap.as_str()
        } else {
            "none"
        };
        assert_eq!(got, want, "{heap:?}");
    }
    assert!(
        r.out.contains("ran out of their heap in ") && r.out.contains("s: evaluating them apart"),
        "{}",
        r.out
    );
    assert!(
        r.out
            .lines()
            .any(|l| l.starts_with("evaluated 2 outputs, ") && l.contains(" in ")),
        "{}",
        r.out
    );
}

/// An output nix flake check checks some other way is refused, before
/// anything is evaluated.
#[test]
fn outputs_it_cant_check_are_refused() {
    let g = Gate::new();
    let r = g.apart(&g.flake(
        r#"{
      checks.${system}.a = drv "a";
      overlays.o = final: prev: { };
      apps.${system}.x = { type = "app"; program = "/bin/sh"; };
      lib.f = x: x;
    }"#,
    ));
    assert!(
        r.fails_with(r#"this flake has ["apps","overlays"]"#),
        "{}",
        r.out
    );
    assert!(
        r.entries().is_empty() && r.builds().is_empty(),
        "{:?}",
        r.calls
    );
}

/// Modules, templates, lib and unknown outputs are checked as nix flake
/// check checks them.
#[test]
fn other_outputs_are_checked_as_nix_flake_check_does() {
    let g = Gate::new();
    let r = g.apart(&g.flake(
        r#"{
      checks.${system}.a = drv "a";
      nixosModules = { m = { }; f = { config, ... }: throw "not applied"; };
      templates.t = { path = ./.; description = "a template"; welcomeText = "hi"; };
      lib.deep = throw "not forced";
      foo = { };
      "" = { };
    }"#,
    ));
    assert_eq!(r.code, 0, "{}", r.out);
    assert!(
        r.out.contains("warning: unknown flake output 'foo'")
            && r.out.contains("warning: unknown flake output ''"),
        "{}",
        r.out
    );
    assert!(
        !r.out.contains("warning: unknown flake output 'lib'"),
        "{}",
        r.out
    );
    assert!(
        r.entries().len() == 1 && !r.builds().is_empty(),
        "{:?}",
        r.calls
    );
    for (outputs, error) in [
        (r#"nixosModules.bad = throw "bad module";"#, "bad module"),
        (
            "nixosModules = null;",
            "flake output 'nixosModules' is not an attribute set",
        ),
        (r#"lib = throw "bad lib";"#, "bad lib"),
        (r#"foo = throw "bad foo";"#, "bad foo"),
        (
            "templates = null;",
            "flake output 'templates' is not an attribute set",
        ),
        (
            "templates.t = null;",
            "flake output 'templates.t' is not an attribute set",
        ),
        (
            r#"templates.t.description = "d";"#,
            "template 'templates.t' lacks attribute 'path'",
        ),
        (
            r#"templates.t = { path = ./nowhere; description = "d"; };"#,
            "refers to a non-existent path",
        ),
        (
            "templates.t.path = ./.;",
            "template 'templates.t' lacks attribute 'description'",
        ),
        (
            "templates.t = { path = ./.; description = 1; };",
            "is not a string without context",
        ),
        (
            r#"templates.t = { path = ./.; description = "d"; extra = 1; };"#,
            "has unsupported attribute 'extra'",
        ),
    ] {
        let r = g.apart(&g.flake(&format!(
            r#"{{ checks.${{system}}.a = drv "a"; {outputs} }}"#
        )));
        assert!(r.fails_with(error), "{outputs}: {}", r.out);
        assert!(r.entries().is_empty(), "{outputs}: {:?}", r.calls);
    }
}

/// A flake with a nixConfig is refused, before anything is evaluated.
#[test]
fn a_nix_config_is_refused() {
    let g = Gate::new();
    let d = g.flake_with(
        r#"{ checks.${system}.a = drv "a"; }"#,
        "nixConfig.allow-import-from-derivation = false;",
    );
    let accepting = format!("{}\naccept-flake-config = true", g.nix_config);
    let r = g.run(
        &d,
        Run {
            env: &[("NIX_CONFIG", &accepting)],
            ..Run::default()
        },
    );
    assert!(
        r.fails_with("can't carry this flake's nixConfig"),
        "{}",
        r.out
    );
    assert!(
        r.entries().is_empty() && r.builds().is_empty(),
        "{:?}",
        r.calls
    );
}

/// A malformed output fails it, as nix flake check fails it.
#[test]
fn a_malformed_output_fails_it() {
    let g = Gate::new();
    let system = &g.system;
    for (outputs, error) in [
        (
            "checks = null;",
            "flake output 'checks' is not an attribute set".to_owned(),
        ),
        (
            "formatter = null;",
            "flake output 'formatter' is not an attribute set".to_owned(),
        ),
        (
            "packages = 1;",
            "flake output 'packages' is not an attribute set".to_owned(),
        ),
        (
            "devShells.${system} = null;",
            format!("flake output 'devShells.{system}' is not an attribute set"),
        ),
        (
            "nixosConfigurations = null;",
            "flake output 'nixosConfigurations' is not an attribute set".to_owned(),
        ),
        (
            "legacyPackages = null;",
            "flake output 'legacyPackages' is not an attribute set".to_owned(),
        ),
        (
            "legacyPackages.nodash = { };",
            "'nodash' in flake output 'legacyPackages' is not a valid system type".to_owned(),
        ),
        (
            "packages.nodash = { };",
            "'nodash' in flake output 'packages' is not a valid system type".to_owned(),
        ),
        (
            r#"devShells.nodash = throw "evaluated it";"#,
            "'nodash' in flake output 'devShells' is not a valid system type".to_owned(),
        ),
    ] {
        let base = if outputs.starts_with("packages") {
            r#"checks.${system}.ok = drv "ok";"#
        } else {
            r#"packages.${system}.p = drv "p";"#
        };
        let r = g.apart(&g.flake(&format!("{{ {base} {outputs} }}")));
        assert!(r.fails_with(&error), "{outputs}: {}", r.out);
        assert!(r.entries().is_empty(), "{outputs}: {:?}", r.calls);
    }
}

/// Every check is built under its own name, whatever the name.
#[test]
fn every_check_is_built_under_its_own_name() {
    let g = Gate::new();
    let d = g.flake(
        r#"{
      checks.${system} = {
        a = drv "n0"; "a.b" = drv "n1"; "back\\slash" = drv "n2"; "quo\"te" = drv "n3";
        "sp ace" = drv "n4"; "tab\there" = drv "n5"; "new\nline" = drv "n6"; "$(touch pwned)" = drv "n7";
      };
    }"#,
    );
    let r = g.run(
        &d,
        Run {
            skip: "a",
            ..Run::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.out);
    let b = r.build();
    assert!(!b.contains("-n0.drv"), "{b}");
    for n in 1..8 {
        assert!(b.contains(&format!("-n{n}.drv^*")), "{n}: {b}");
    }
    assert!(!d.join("pwned").exists(), "a name ran as a command");
    let d = g.flake(r#"{ checks.${system} = { "back\\slash" = drv "n2"; ok = drv "ok"; }; }"#);
    let r = g.run(
        &d,
        Run {
            build_fail: "-n2.drv",
            ..Run::default()
        },
    );
    assert_ne!(r.code, 0, "{}", r.out);
}

/// No checks, no build.
#[test]
fn no_checks_no_build() {
    let g = Gate::new();
    let r = g.apart(&g.flake(r#"{ packages.${system}.p = drv "p"; }"#));
    assert!(
        r.code == 0 && r.entries().len() == 1 && r.builds().is_empty(),
        "{} {:?}",
        r.out,
        r.calls
    );
}

/// A check whose first output isn't out is built, every output of it.
#[test]
fn every_output_of_a_check_is_built() {
    let g = Gate::new();
    let d = g.flake(
        r#"{ checks.${system}.multi = derivation {
      name = "multi"; inherit system; builder = "/bin/sh"; outputs = [ "dev" "out" ]; args = [ "-c" "echo > $dev; echo > $out" ];
    }; }"#,
    );
    let r = g.run(&d, Run::default());
    assert_eq!(r.code, 0, "{}", r.out);
    assert!(r.build().ends_with("-multi.drv^*"));
}

/// A build that stops making progress fails rather than hold its runner for
/// hours (#1102): every build the gate runs reads nix's max-silent-time as an
/// hour, as nix itself reads its config, and the case's own config still holds
/// (its store, without which nothing here would build).
#[test]
fn every_build_gives_up_on_an_hour_of_silence() {
    let g = Gate::new();
    let every = g.flake(EVERY);
    for skip in ["", "vm"] {
        let r = g.run(
            &every,
            Run {
                skip,
                ..Run::default()
            },
        );
        assert_eq!(r.code, 0, "{skip}: {}", r.out);
        let builds = r.builds().len();
        let silent = super::lines(&g.s.join("nix.log.silent"));
        assert!(builds > 0, "{skip}: {:?}", r.calls);
        assert_eq!(silent.len(), builds, "{skip}: {:?}", r.calls);
        assert!(silent.iter().all(|s| s == "3600"), "{skip}: {silent:?}");
    }
}
