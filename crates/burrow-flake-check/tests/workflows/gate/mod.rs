//! The shared CI's Stage 2 gate steps (`plan` -> build-only `leg` -> `gate`
//! join, and single-job `check` for machine runners): nix evaluates test
//! flakes for real, in a store of its own, with stand-ins for `nix build`.
//! The derivations are evaluated a batch to a nix process, each stays a GC
//! root until it's built, only the checks are built, every output is checked as nix
//! flake check checks it, a failed evaluation or build fails the gate, every
//! evaluation reads one snapshot of the checkout, and a flake with an output
//! the planner doesn't check, or with a nixConfig, is refused rather than
//! half checked. In multi-job runs, `plan` evaluates once, builds shared cold
//! derivations once, exports planned leg `.drv` closures with a SHA-256
//! digest, and emits a dynamic leg matrix; build-only legs evaluate nothing;
//! and `gate` joins every leg's result and log into the unified result file.
//! Where the machine has heavy's slots (the real heavy, on a slot of its
//! own), a check with a VM test to run waits for one, once the others are
//! built, and a runner without them takes none.
//!
//! Each case has a store, and a scratch directory, of its own. The cases are
//! by what they hold the gate to: the outputs it checks, the derivations it
//! takes, the checkout it reads, the Stage 2 plan/leg/join split, and the
//! slot its VM tests wait for.

use std::fs;
use std::path::{Path, PathBuf};

use crate::harness::{
    Scratch, output, read, repo_file, script, step, text, which, workflow, write,
};

mod checkout;
mod derivations;
mod errors;
mod legs;
mod listed;
mod negative;
mod outputs;
mod slots;
mod store;

/// What the stand-ins keep beside their log, `nix.log`, cleared before
/// each run.
const LOGS: [&str; 12] = [
    "", ".links", ".slot", ".roots", ".overlap", ".valid", ".flaky", ".tried", ".shown", ".silent",
    ".config", ".heap",
];

/// A case's runner: real nix for evaluation, in a store under its scratch
/// directory, so it runs in the build sandbox; builds are only logged, and
/// fail on request.
struct Gate {
    s: Scratch,
    nix_config: String,
    system: String,
    flakes: std::cell::Cell<usize>,
}

/// What the gate did: its exit code, what it printed, and nix's calls as
/// the stand-ins logged them.
struct Ran {
    code: i32,
    out: String,
    calls: Vec<String>,
}

impl Ran {
    /// The entries each nix that evaluated outputs took, as `0 1 2`.
    fn batches(&self) -> Vec<&str> {
        batches(&self.calls)
    }

    /// Every evaluation of an output, as `eval entry N`: one for each entry
    /// of each batch, however many a nix took.
    fn entries(&self) -> Vec<String> {
        self.batches()
            .iter()
            .flat_map(|b| b.split(' ').map(|n| format!("eval entry {n}")))
            .collect()
    }

    /// Each output evaluated, once, as `eval entry N`, in order.
    fn evaluated(&self) -> Vec<String> {
        let mut each = self.entries();
        each.sort();
        each.dedup();
        each
    }

    /// Whether the `n` outputs were evaluated as the planner splits a batch
    /// that fails: all of them in one nix first, then only the halves of
    /// one that failed (`src/planner/batch.rs`), none twice.
    fn split_from_one(&self, n: usize) -> bool {
        fn halves(r: std::ops::Range<usize>, tree: &mut Vec<String>) {
            tree.push(
                r.clone()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            if r.len() > 1 {
                let mid = r.start + r.len() / 2;
                halves(r.start..mid, tree);
                halves(mid..r.end, tree);
            }
        }
        let mut tree = Vec::new();
        halves(0..n, &mut tree);
        let ran = self.batches();
        let mut once = ran.clone();
        once.sort_unstable();
        once.dedup();
        ran.first() == Some(&tree[0].as_str())
            && once.len() == ran.len()
            && ran.iter().all(|b| tree.iter().any(|t| t == b))
    }

    fn builds(&self) -> Vec<&str> {
        self.calls
            .iter()
            .map(String::as_str)
            .filter(|c| c.starts_with("build "))
            .collect()
    }

    /// The one build.
    fn build(&self) -> &str {
        match self.builds()[..] {
            [b] => b,
            ref b => panic!("not one build: {b:?}\n{}", self.out),
        }
    }

    fn fails_with(&self, error: &str) -> bool {
        self.code != 0 && self.out.contains(error)
    }
}

/// How a case runs the single-job gate (`check` job's `gate` step).
#[derive(Default)]
struct Run<'a> {
    skip: &'a str,
    build_fail: &'a str,
    env: &'a [(&'a str, &'a str)],
}

impl Gate {
    fn new() -> Gate {
        let s = Scratch::default();
        // Store delivery of burrow-flake-check has its own real-Nix test in
        // store.rs and flake-gate. Here the nix stub intercepts run.sh's
        // `nix build ...#burrow-flake-check` and links the workspace binary so
        // workflow tests run the real runner without network/store inputs.
        let runner_hook = crate::harness::runner_build_hook(&s);
        let nix = which("nix");
        let (real_nix, real_bin) = (nix.display(), nix.parent().unwrap().display());
        // No binary cache: nothing in a case's store comes from one, and
        // asking one for an output the store hasn't got (the gate roots a VM
        // test's outputs that way) waits on the network, seconds of retries
        // each time in the build sandbox, which has none.
        let nix_config = format!(
            "experimental-features = nix-command flakes\nflake-registry =\nsubstituters =\nstore = {}",
            s.join("store").display()
        );
        // A build collects garbage first, as a GC on the runner could between
        // the evaluations and the build, and every derivation it's given
        // must survive it. A flake check evaluates as nix's does, and builds
        // nothing, and whatever a build before it kept as a root must still
        // be one.
        s.stub(
            "nix",
            &format!(
                r#"{runner_hook}case $1 in
  build)
    case " $* " in *" --dry-run "*) exec {real_nix} "$@" ;; esac
    echo "$*" >> "$NIX_LOG"
    {real_nix} config show max-silent-time >> "$NIX_LOG.silent"
    echo "$({real_nix} config show timeout) $*" >> "$NIX_LOG.timeout"
    # Where it would substitute from, and whether a flake's config or an
    # unsandboxed build could change that (store.rs).
    {real_nix} config show --json | jq -c '{{substituters: .substituters.value, "accept-flake-config": .["accept-flake-config"].value, sandbox: .sandbox.value}}' >> "$NIX_LOG.config"
    if [ -n "$HEAVY_SLOT" ]; then
      echo "$*" >> "$NIX_LOG.slot"
      echo "$HEAVY_JOBS" > "$NIX_LOG.jobs"
      {real_nix} config show --json > "$NIX_LOG.settings"
    fi
    {real_bin}/nix-store --gc > /dev/null 2>&1
    prev=
    for a in "$@"; do
      [ "$prev" = --out-link ] && echo "$a" >> "$NIX_LOG.links"
      prev=$a
      case $a in /nix/store/*) {real_bin}/nix-store --check-validity "${{a%^*}}" || exit 1 ;; esac
    done
    [ -z "$BUILD_FAIL" ] || case "$*" in *"$BUILD_FAIL"*) exit 1 ;; esac
    # One naming BUILD_HANG goes on as a VM test can, for half an hour on
    # a runner, here four minutes, until it's stopped.
    [ -z "$BUILD_HANG" ] || case "$*" in *"$BUILD_HANG"*) sleep 240; exit 1 ;; esac
    # Or, for each derivation it's given, when one in its closure holds, as
    # nix's compact JSON, one of BUILD_FAIL_TEXT, or BUILD_SIGNAL_TEXT (its
    # builder killed), or BUILD_TIMEOUT_TEXT (its builder never ending), or
    # BUILD_FLAKY_TEXT in the first BUILD_FLAKY_TIMES builds (2 if not
    # given): nix's error for each that failed, its builder exiting
    # BUILD_EXIT (1 if not given), or timing out, as nix says it, unnamed,
    # at its timeout (its max-silent-time if none), and for the one given,
    # in nix's words. One with none of them is built, its outputs in the
    # store (nix-store, below, says), and the rest are tried too, as
    # --keep-going does.
    flaky=
    if [ -n "$BUILD_FLAKY_TEXT" ]; then
      n=$(cat "$NIX_LOG.flaky" 2> /dev/null || echo 0)
      [ "$n" -ge "${{BUILD_FLAKY_TIMES:-2}}" ] || flaky=$BUILD_FLAKY_TEXT
      echo $((n + 1)) > "$NIX_LOG.flaky"
    fi
    failed=0
    for a in "$@"; do
      case $a in /nix/store/*.drv*) ;; *) continue ;; esac
      d=${{a%^*}}
      bad=$({real_nix} derivation show -r "$d" | jq -r --arg fail "$BUILD_FAIL_TEXT $flaky" --arg signal "$BUILD_SIGNAL_TEXT" --arg timeout "$BUILD_TIMEOUT_TEXT" '
        def holds($ps): tojson as $j | $ps | split(" ") | any(.[]; . != "" and (. as $p | $j | contains($p)));
        (.derivations // .) | to_entries[] | (if .key | contains("/") then .key else "/nix/store/" + .key end) as $k
        | if .value | holds($signal) then "\($k) signal" elif .value | holds($timeout) then "\($k) timeout" elif .value | holds($fail) then "\($k) exit" else empty end')
      if [ -z "$bad" ]; then
        {real_bin}/nix-store -q --outputs "$d" >> "$NIX_LOG.valid"
        continue
      fi
      failed=1
      while read -r k how; do
        if [ "$how" = timeout ]; then
          echo "building '$k'..." >&2
          t=$({real_nix} config show timeout)
          [ "$t" != 0 ] || t=$({real_nix} config show max-silent-time)
          echo "error: timed out after $t seconds" >&2
          continue
        fi
        echo "error: Cannot build '$k'." >&2
        if [ "$how" = signal ]; then
          echo "       Reason: builder failed due to signal 9 (Killed)." >&2
        else
          echo "       Reason: builder failed with exit code ${{BUILD_EXIT:-1}}." >&2
        fi
      done <<< "$bad"
      if ! grep -q "^$d " <<< "$bad"; then
        echo "error: Cannot build '$d'." >&2
        echo "       Reason: 1 dependency failed." >&2
      fi
    done
    exit $failed ;;
  flake) [ "$2" = check ] && {{
    echo "$*" >> "$NIX_LOG"
    {real_nix} config show max-silent-time >> "$NIX_LOG.silent"
    if [ -n "$HEAVY_SLOT" ]; then
      echo "$*" >> "$NIX_LOG.slot"
      echo "$HEAVY_JOBS" > "$NIX_LOG.jobs"
      {real_nix} config show --json > "$NIX_LOG.settings"
    fi
    if [ -e "$NIX_LOG.links" ]; then
      while read -r link; do [ -d "${{link%/*}}" ] || {{ echo "the built checks' roots went before nix flake check"; exit 1; }}; done < "$NIX_LOG.links"
    fi
    exec {real_nix} flake check --no-build "${{@:3}}"; }} ;;
  # An older nix's JSON, if asked: store paths for names, structured attrs in
  # the env.
  derivation)
    # Nothing nix's JSON could be, from the second time it's asked about
    # what DRV_SHOW_BREAK names.
    [ -z "$DRV_SHOW_BREAK" ] || case "$*" in *"$DRV_SHOW_BREAK"*)
      if [ -e "$NIX_LOG.shown" ]; then echo '{{}}'; exit 0; fi
      : > "$NIX_LOG.shown" ;; esac
    if [ -n "$OLD_JSON" ]; then
      {real_nix} "$@" | jq '.derivations | with_entries(.key = "/nix/store/" + .key | .value |= (
        if .structuredAttrs then .env.__json = (.structuredAttrs | tojson) | del(.structuredAttrs) else . end))'
      exit
    fi ;;
  # Each evaluation, logged as the plan or the entries it evaluates.
  eval)
    what=
    for a in "$@"; do
      case $a in
        *"; indices = [ "*) n=${{a##*'indices = [ '}}; what="entries ${{n%%' ];'*}}" ;;
        *'{{ system = "'*) what=plan ;;
      esac
    done
    [ -z "$what" ] || echo "eval $what" >> "$NIX_LOG"
    # The heap each evaluation of entries is capped at, and, for EVAL_HEAP,
    # one capped that evaluates more entries than that many out of it, as
    # nix says.
    if [ "${{what#entries }}" != "$what" ]; then
      echo "${{GC_MAXIMUM_HEAP_SIZE:-none}} $what" >> "$NIX_LOG.heap"
      if [ -n "$EVAL_HEAP" ] && [ -n "$GC_MAXIMUM_HEAP_SIZE" ] &&
        [ "$(echo "${{what#entries }}" | wc -w)" -gt "$EVAL_HEAP" ]; then
        echo "error: out of memory" >&2
        exit 1
      fi
    fi
    # Killed, as a limit would, when it evaluates what this names, or
    # from the second time it does what EVAL_KILL_AGAIN names; out of
    # memory, as nix says it is, for EVAL_OOM; and for EVAL_DAEMON, with
    # the daemon out of reach, as nix says it under the frames of the
    # builtin that reached for it, unless it evaluates in a store of its
    # own.
    [ -z "$EVAL_KILL" ] || case "$*" in *"$EVAL_KILL"*) exit 137 ;; esac
    [ -z "$EVAL_KILL_AGAIN" ] || case "$*" in *"$EVAL_KILL_AGAIN"*)
      [ ! -e "$NIX_LOG.tried" ] || exit 137
      : > "$NIX_LOG.tried" ;; esac
    [ -z "$EVAL_OOM" ] || case "$*" in *"$EVAL_OOM"*)
      echo '@nix {{"action":"msg","level":0,"msg":"\u001b[31;1merror:\u001b[0m out of memory"}}' >&2
      exit 1 ;; esac
    [ -z "$EVAL_DAEMON" ] || case "$*" in *"--store "*) ;; *"$EVAL_DAEMON"*)
      echo '@nix {{"action":"msg","column":null,"file":null,"level":0,"line":null,"msg":"\u001b[31;1merror:\u001b[0m\n       … while calling the '"'"'derivationStrict'"'"' builtin\n         at «nix-internal»/derivation-internal.nix:37:12:\n\n       \u001b[31;1merror:\u001b[0m cannot connect to socket at '"'"'/nix/var/nix/daemon-socket/socket'"'"': Connection refused"}}' >&2
      exit 1 ;; esac
    # The checkout edited once the plan is made, if asked.
    [ -z "$EDIT" ] || case $what in "entries 0" | "entries 0 "*) cp -- "$EDIT" "$EDIT_TO" ;; esac
    # How many evaluations of entries run at once, each held a second, if
    # asked: one line each, as it starts.
    if [ -n "$EVAL_OVERLAP" ] && [ "${{what#entries }}" != "$what" ]; then
      mkdir -p "$NIX_LOG.running"
      : > "$NIX_LOG.running/$$"
      ls "$NIX_LOG.running" | wc -l >> "$NIX_LOG.overlap"
      sleep 1
      {real_nix} "$@" && rc=0 || rc=$?
      rm -- "$NIX_LOG.running/$$"
      exit $rc
    fi ;;
esac
exec {real_nix} "$@"
"#
            ),
        );
        // Each evaluation without eval-apart, logged as the plan or the
        // checks: the ones given the flake's URL, so not eval-apart's look at
        // its nixConfig or its rooting.
        s.stub(
            "nix-instantiate",
            &format!(
                r#"args=("$@")
what=
while [ $# -gt 0 ]; do
  case $1 in
    --arg) [ "$2" = builds ] && what=checks; shift 3 ;;
    --argstr) [ "$2" = url ] && what=${{what:-plan}}; shift 3 ;;
    --option) shift 3 ;;
    --expr | --add-root) shift 2 ;;
    *) shift ;;
  esac
done
[ -z "$what" ] || echo "nix-instantiate $what" >> "$NIX_LOG"
exec {real_bin}/nix-instantiate "${{args[@]}}"
"#
            ),
        );
        // Builds are only logged, so whether an output is built is the
        // case's to say, or the build stand-in's for those it built.
        s.stub(
            "nix-store",
            &format!(
                r#"if [ "$1" = --check-validity ] && [ -e "$NIX_LOG.valid" ]; then
  for p in "${{@:2}}"; do grep -qxF -- "$p" "$NIX_LOG.valid" || exec {real_bin}/nix-store "$@"; done
  exit 0
fi
if [ "$1" = --add-root ] && [ -n "$ALL_BUILT" ]; then
  echo "root $2 $5" >> "$NIX_LOG.roots"
  exit 0
fi
if [ "$1" = -q ] && [ "$2" = -R ] && [ -n "$NO_CLOSURE" ]; then exit 1; fi
exec {real_bin}/nix-store "$@"
"#
            ),
        );
        let mut cmd = s.command(&nix);
        cmd.args(["config", "show", "system"])
            .env("NIX_CONFIG", &nix_config)
            .env("XDG_CACHE_HOME", s.join("cache"));
        let out = output(cmd);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let system = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        Gate {
            s,
            nix_config,
            system,
            flakes: std::cell::Cell::new(0),
        }
    }

    /// A new directory for a flake.
    fn dir(&self) -> PathBuf {
        self.flakes.set(self.flakes.get() + 1);
        let d = self.s.join(&format!("flake{}", self.flakes.get()));
        fs::create_dir(&d).unwrap();
        d
    }

    /// A test flake, committed to git as a checkout is: `top` beside its
    /// outputs, which have `system` and `drv NAME` in scope.
    fn flake_with(&self, outputs: &str, top: &str) -> PathBuf {
        let d = self.dir();
        let system = &self.system;
        write(
            &d.join("flake.nix"),
            &format!(
                r#"{{
  {top}
  outputs = {{ self }}:
    let
      system = "{system}";
      drv = name: derivation {{ inherit name system; builder = "/bin/sh"; args = [ "-c" "echo > $out" ]; }};
    in
    {outputs};
}}
"#
            ),
        );
        self.commit_all(&d);
        d
    }

    fn flake(&self, outputs: &str) -> PathBuf {
        self.flake_with(outputs, "")
    }

    fn commit_all(&self, d: &Path) {
        self.s.git(d, &["init", "-q"]);
        self.s.git(d, &["add", "flake.nix"]);
        self.s.git(d, &["commit", "-qm", "flake"]);
    }

    /// A derivation of this system, for a flake.nix written whole.
    fn drv(&self, name: &str) -> String {
        format!(
            r#"derivation {{ name = "{name}"; system = "{}"; builder = "/bin/sh"; args = [ "-c" "echo > $out" ]; }}"#,
            self.system
        )
    }

    /// Where the stand-ins log nix's calls: `.slot` beside it has those made
    /// in a slot, `.links` the out-links, `.roots` what was rooted.
    fn log(&self) -> PathBuf {
        self.s.join("nix.log")
    }

    /// Clear the stand-ins' logs and any prior run outputs before a step.
    fn clear_logs(&self) {
        for suffix in LOGS {
            let _ = fs::remove_file(self.s.join(&format!("nix.log{suffix}")));
        }
        for name in ["result.json", "flake.log", "gate-error"] {
            let p = self.s.join(name);
            if p.is_file() {
                let _ = fs::remove_file(p);
            }
        }
    }

    /// The single-job gate step's script (`check` job, `burrow-flake-check run`),
    /// and its environment for a run, with the logs of a run before cleared.
    fn gate_step(&self, r: &Run) -> (String, Vec<(String, String)>) {
        self.clear_logs();
        let wf = workflow(".github/workflows/flake-check.yml");
        let path = |p: PathBuf| p.to_str().unwrap().to_owned();
        // A case's own env comes last, so it wins (PATH among it).
        let env: Vec<(String, String)> = [
            ("NIX_CONFIG", self.nix_config.clone()),
            ("XDG_CACHE_HOME", path(self.s.join("cache"))),
            ("NIX_LOG", path(self.log())),
            ("SKIP", r.skip.to_owned()),
            ("BUILD_FAIL", r.build_fail.to_owned()),
            ("RUNNER_TEMP", path(self.s.path().to_path_buf())),
            ("TOOLS", path(repo_file(".github/flake-check"))),
        ]
        .into_iter()
        .chain(r.env.iter().copied().map(|(k, v)| (k, v.to_owned())))
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        (script(step(&wf["jobs"]["check"], "gate")).to_owned(), env)
    }

    /// Run a Stage 2 workflow job step (`plan`/`plan`, `plan`/`shared`,
    /// `leg`/`leg`, or `gate`/`gate`) in `dir` with the gate's Nix stand-ins.
    fn run_wf_step(
        &self,
        job: &str,
        step_id: &str,
        dir: &Path,
        runner_temp: &Path,
        extra: &[(&str, &str)],
    ) -> (crate::harness::Ran, Vec<String>) {
        for suffix in LOGS {
            let _ = fs::remove_file(self.s.join(&format!("nix.log{suffix}")));
        }
        let wf = workflow(".github/workflows/flake-check.yml");
        let path = |p: &Path| p.to_str().unwrap().to_owned();
        let env: Vec<(String, String)> = [
            ("NIX_CONFIG", self.nix_config.clone()),
            ("XDG_CACHE_HOME", path(&self.s.join("cache"))),
            ("NIX_LOG", path(&self.log())),
            ("RUNNER_TEMP", path(runner_temp)),
            ("TOOLS", path(&repo_file(".github/flake-check"))),
        ]
        .into_iter()
        .chain(extra.iter().copied().map(|(k, v)| (k, v.to_owned())))
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let env_ref: Vec<(&str, &str)> =
            env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let ran = self
            .s
            .bash(script(step(&wf["jobs"][job], step_id)), dir, &env_ref);
        (ran, self.calls())
    }

    fn run(&self, dir: &Path, r: Run) -> Ran {
        let (script, env) = self.gate_step(&r);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let ran = self.s.bash(&script, dir, &env);
        self.ran(ran.code, ran.said())
    }

    /// What a run of the gate came to, from how it ended and what it printed.
    fn ran(&self, code: i32, out: String) -> Ran {
        // The roots last only as long as the gate.
        let left: Vec<_> = fs::read_dir(self.s.path())
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| {
                n.starts_with("eval-apart.")
                    || n.starts_with("flake-plan.")
                    || n.starts_with("flake-run.")
                    || n.starts_with("flake-leg.")
            })
            .collect();
        assert!(
            left.is_empty(),
            "GC roots or the snapshot left behind: {left:?}"
        );
        Ran {
            code,
            out,
            calls: self.calls(),
        }
    }

    /// nix's calls so far, as the stand-ins logged them.
    fn calls(&self) -> Vec<String> {
        lines(&self.log())
    }

    fn apart(&self, dir: &Path) -> Ran {
        self.run(dir, Run::default())
    }
}

/// The entries each nix that evaluated outputs took, as `0 1 2`, from
/// nix's calls.
fn batches(calls: &[String]) -> Vec<&str> {
    calls
        .iter()
        .filter_map(|c| c.strip_prefix("eval entries "))
        .collect()
}

/// A log's lines, none if it isn't there.
fn lines(path: &Path) -> Vec<String> {
    if path.exists() {
        read(path).lines().map(str::to_owned).collect()
    } else {
        Vec::new()
    }
}

#[test]
fn the_step_takes_its_inputs_and_runs_its_files_at_the_workflows_commit() {
    let wf = workflow(".github/workflows/flake-check.yml");
    // Single-job machine runner (`check`): runs `burrow-flake-check run`.
    let check = &wf["jobs"]["check"];
    let s = step(check, "gate");
    assert_eq!(s["shell"], "bash");
    assert_eq!(
        s["env"],
        crate::harness::yaml(
            "{TREE_SOURCE: '${{ inputs.gate-reuse }}', SKIP: '${{ inputs.build-skip }}', \
             TOOLS: '${{ github.workspace }}/.flake-check/.github/flake-check', \
             BUILDS: \"${{ inputs.install-nix && vars.BURROW_BUILDS_URL || '' }}\", \
             BUILDS_SUBSTITUTER: \"${{ inputs.install-nix && vars.BURROW_BUILDS_URL || '' }}\", \
             BURROW_BUILDS_PUBLIC_KEY: \"${{ inputs.install-nix && vars.BURROW_BUILDS_PUBLIC_KEY || '' }}\"}"
        )
    );
    assert!(text(&s["run"]).contains(r#"bash "$TOOLS/run.sh" run"#));
    assert!(!text(&s["run"]).contains("gate.sh"));
    // Multi-job Stage 2 (`plan`, `leg`, `gate`): each runs `run.sh` with its
    // own subcommand from the workflow's pinned commit.
    assert!(
        text(&step(&wf["jobs"]["plan"], "plan")["run"]).contains(r#"bash "$TOOLS/run.sh" plan"#)
    );
    assert!(
        text(&step(&wf["jobs"]["plan"], "shared")["run"])
            .contains(r#"bash "$TOOLS/run.sh" shared"#)
    );
    assert!(text(&step(&wf["jobs"]["leg"], "leg")["run"]).contains(r#"bash "$TOOLS/run.sh" leg"#));
    assert!(
        text(&step(&wf["jobs"]["gate"], "gate")["run"]).contains(r#"bash "$TOOLS/run.sh" join"#)
    );
    assert!(
        !repo_file(".github/flake-check/gate.sh").exists(),
        "replaced gate.sh must be deleted"
    );
    // Its files, as the workflow's own commit has them (whatever ref its
    // caller named), checked out where TOOLS says, before it: the gate's
    // tools, the flaky action its flaky steps use, and the crates.
    let steps = crate::harness::steps(check);
    let at = steps.iter().position(|x| x["id"] == "gate").unwrap();
    let tools = steps[..at]
        .iter()
        .rfind(|x| x["with"]["path"] == ".flake-check")
        .unwrap();
    assert!(
        text(&tools["uses"]).starts_with("actions/checkout@"),
        "{tools:?}"
    );
    assert_eq!(
        tools["with"],
        crate::harness::yaml(
            "{repository: '${{ job.workflow_repository }}', ref: '${{ job.workflow_sha }}', \
             path: .flake-check, persist-credentials: false, sparse-checkout: \".github/flake-check\\n.github/actions/flaky\\ncrates\\nlib\\n\"}"
        )
    );
    // Every run but gate-reuse's hit, which builds nothing (reuse.rs).
    assert_eq!(
        tools["if"], "needs.reuse.outputs.hit != 'true'",
        "{tools:?}"
    );
    // The plan it splices in is beside it.
    assert!(
        read(&repo_file("crates/burrow-flake-check/src/gate.rs"))
            .contains("use super::plan::PLAN;")
    );
}

/// A flake with an output of every kind the gate checks, and two it never
/// evaluates.
const EVERY: &str = r#"{
      checks.${system} = { a = drv "a"; vm = drv "vm"; };
      packages.${system}.p = drv "p";
      devShells.${system}.default = drv "shell";
      formatter.${system} = drv "fmt";
      nixosConfigurations.box.config.system.build.toplevel = drv "box";
      # The gate never evaluates legacyPackages; nor does nix flake check.
      legacyPackages.${system}.huge = throw "evaluated legacyPackages";
      # Nor any other system's outputs.
      checks.other-system.broken = throw "evaluated another system";
    }"#;
