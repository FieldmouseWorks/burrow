//! A machine for the steps' tests: its clone of the flake at main, GitHub's
//! copy beside it as a bare repo, HOST-update's state, and stand-ins for
//! what the steps run as the machine's user.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use burrow_github::{Failed, Response};
use serde_json::{Value, json};

use crate::config::Tools;
use crate::{Config, Train};

/// The branch its PR comes from, in a train repo.
pub const BRANCH: &str = "box-update";

/// nix's stand-in, as `bin` says it.
const NIX: &str = r#"#!/bin/sh
printf '%s\n' "$*" >>"$HOME/nix.log"
[ ! -e "$HOME/nix-down" ] || { echo "error: build failed" >&2; exit 1; }
[ ! -e "$HOME/nix-says-nothing" ] || exit 0
breaks() {
  [ -s "$HOME/$1" ] && git -C "$2" show "$3:flake.lock" 2>/dev/null | grep -qF -f "$HOME/$1"
}
pin_content() {
  d=$1 c=$2 a=$3
  if [ -e "$HOME/pin-static-$a" ]; then
    cat "$HOME/pin-static-$a"
  elif [ -e "$HOME/pin-input-$a" ]; then
    inp=$(cat "$HOME/pin-input-$a")
    rev=$(git -C "$d" show "$c:flake.lock" 2>/dev/null | sed -n "s|^\"$inp\": {\"locked\": {\"rev\": \"\([0-9a-f]*\)\"}}.*|\1|p")
    printf '%s:%s\n' "$a" "$rev"
  else
    printf '%s:%s\n' "$a" "$(printf '%s\n' "$(git -C "$d" ls-tree "$c" -- flake.lock system.nix)" | sha256sum | cut -c1-16)"
  fi
}
case "$1 $2" in
  "flake metadata")
    printf '{"locks": '
    cat "$4/flake.lock"
    echo '}'
    exit ;;
  "flake update")
    [ ! -e "$HOME/unfetchable-$3" ] || { echo "error: unable to download $3" >&2; exit 1; }
    [ -e "$HOME/upstream-$3" ] || exit 0
    sed -i "s|^\"$3\": {\"locked\": {\"rev\": \"[0-9a-f]*\"}}|\"$3\": {\"locked\": {\"rev\": \"$(cat "$HOME/upstream-$3")\"}}|" "$5/flake.lock"
    exit ;;
esac
case "$1 $2" in "eval --raw")
  [ ! -e "$HOME/eval-dies" ] || { rm -f "$HOME/eval-dies"; kill -9 $$; }
  ref=$(printf '%s\n' "$3" | sed -n 's|^git+file://\([^?]*\)?rev=\([0-9a-f]*\)#checks\.[^.]*\.\(.*\)\.drvPath$|\1 \2 \3|p')
  [ -n "$ref" ] || exit 9
  set -- $ref
  git -C "$1" cat-file -e "$2^{commit}" 2>/dev/null || { echo "error: no commit $2" >&2; exit 1; }
  extra_pins=$(awk -v c="$3" '$1==c {print $2}' "$HOME/pin-check" 2>/dev/null)
  drv=${HOME%/home}/store/$(printf '%s\n' "$3" "$(git -C "$1" ls-tree -r "$2" -- flake.lock "checks/$3.nix" $extra_pins)" | sha256sum | cut -c1-32)-vm-test-run-$3.drv
  mkdir -p "$HOME/drvs"
  echo "$1 $2 $3" >"$HOME/drvs/${drv##*/}"
  printf '%s' "$drv"
  exit ;;
esac
case "$*" in *'.drv^*')
  drv=$(printf '%s\n' "$*" | sed -n 's|.* \([^ ]*\.drv\)^\*$|\1|p')
  read -r dir commit name <"$HOME/drvs/${drv##*/}" || exit 9
  echo "$name $commit" >>"$HOME/vm-tests"
  echo "ran $*"
  echo "a VM test's log" >&2
  [ ! -e "$HOME/during-check" ] || sh "$HOME/during-check" "$name"
  disconnect=
  if [ -f "$HOME/check-disconnects" ]; then rm -f "$HOME/check-disconnects"; disconnect=1; fi
  if mv "$HOME/after-check" "$HOME/after-check.$$" 2>/dev/null; then sh "$HOME/after-check.$$"; rm "$HOME/after-check.$$"; fi
  if [ -n "$disconnect" ]; then
    echo "error: read of 32768 bytes: Connection reset by peer" >&2
    exit 1
  fi
  if [ -e "$HOME/check-killed" ]; then
    rm "$HOME/check-killed"
    printf "error: Cannot build '%s'.\n       Reason: builder failed due to signal 9 (Killed).\n" "$drv" >&2
    exit 1
  fi
  [ ! -e "$HOME/check-dies" ] || { rm -f "$HOME/check-dies"; kill -9 $$; }
  [ ! -e "$HOME/check-137" ] || { rm -f "$HOME/check-137"; exit 137; }
  [ ! -e "$HOME/check-says" ] || cat "$HOME/check-says" >&2
  [ ! -e "$HOME/check-fails" ] || exit 1
  if [ -e "$HOME/check-flaky" ]; then rm "$HOME/check-flaky"; exit 1; fi
  if [ -e "$HOME/pin-check" ]; then
    while read -r chk pf attr; do
      [ "$chk" = "$name" ] || continue
      want=$(pin_content "$dir" "$commit" "$attr" | tr -d '\n')
      got=$(git -C "$dir" show "$commit:$pf" 2>/dev/null | tr -d '\n' || printf '__MISSING__')
      [ "$got" = "$want" ] || { echo "pin drift: $pf ($attr): got '$got', want '$want'" >&2; exit 1; }
    done <"$HOME/pin-check"
  fi
  ! breaks check-breaks "$dir" "$commit"
  exit
esac
case " $* " in *" --json "*)
  link= targets=
  shift
  while [ $# -gt 0 ]; do
    case $1 in
      --out-link) link=$2; shift ;;
      git+file://*) targets="$targets $1" ;;
    esac
    shift
  done
  if [ -f "$HOME/pins-disconnects" ]; then
    rm -f "$HOME/pins-disconnects"
    echo "error: read of 32768 bytes: Connection reset by peer" >&2
    exit 1
  fi
  [ ! -e "$HOME/pins-fails" ] || { echo "error: pin derivation failed" >&2; exit 1; }
  if [ -e "$HOME/pins-json" ]; then
    cat "$HOME/pins-json"
    exit 0
  fi
  printf '['
  sep= idx=0
  for t in $targets; do
    d=$(printf '%s\n' "$t" | sed -n 's|^git+file://\([^?]*\)?rev=.*|\1|p')
    c=$(printf '%s\n' "$t" | sed -n 's|^.*?rev=\([0-9a-f]*\)#.*|\1|p')
    a=${t#*#}
    git -C "$d" cat-file -e "$c^{commit}" 2>/dev/null || { echo "error: no commit $c" >&2; exit 1; }
    out="${HOME%/home}/store/pin-$idx-$(printf '%s' "$a:$c" | sha256sum | cut -c1-16)"
    if [ -e "$HOME/pin-dir-$a" ]; then
      mkdir -p "$out"
      echo "dir" >"$out/file"
    elif [ -e "$HOME/pin-symlink-$a" ]; then
      ln -sfn /etc/hosts "$out"
    else
      pin_content "$d" "$c" "$a" >"$out"
    fi
    if [ -n "$link" ]; then
      if [ "$idx" = 0 ]; then ln -sfn "$out" "$link"; else ln -sfn "$out" "$link-$idx"; fi
    fi
    printf '%s{"drvPath":"/nix/store/pin-%s.drv","outputs":{"out":"%s"}}' "$sep" "$idx" "$out"
    sep=,
    idx=$((idx + 1))
  done
  echo ']'
  exit 0
esac
expr= ref= link=
while [ $# -gt 0 ]; do
  case $1 in
    --expr) expr=$2; shift ;;
    --out-link) link=$2; shift ;;
    *'#nixosConfigurations.'*) ref=$1 ;;
  esac
  shift
done
if [ -n "$expr" ]; then
  dir=$(printf '%s\n' "$expr" | sed -n 's|.*git+file://\([^?]*\)?rev=.*|\1|p')
  commit=$(printf '%s\n' "$expr" | sed -n 's|.*?rev=\([0-9a-f]*\).*|\1|p')
  stamp=$(printf '%s\n' "$expr" | sed -n 's|.*mkForce \([^;]*\);.*|\1|p')
else
  dir=${ref%%#*}
  commit=$(git -C "$dir" rev-parse HEAD)
  stamp="\"$commit\""
fi
git -C "$dir" rev-parse "$commit^{tree}" >>"$HOME/built"
if [ -f "$HOME/build-disconnects" ]; then
  rm -f "$HOME/build-disconnects"
  echo "error: read of 32768 bytes: Connection reset by peer" >&2
  exit 1
fi
! breaks build-breaks "$dir" "$commit" || { echo "error: build failed" >&2; exit 1; }
sys=${HOME%/home}/store/$(printf '%s\n' "$(git -C "$dir" ls-tree "$commit" -- flake.lock system.nix claude-code.json)" "$stamp" | sha256sum | cut -c1-32)-nixos-system
if [ ! -d "$sys" ]; then
  mkdir -p "$sys/sw/bin"
  git -C "$dir" show "$commit:flake.lock" >"$sys/flake.lock" 2>/dev/null || :
  git -C "$dir" show "$commit:claude-code.json" >"$sys/claude-code.json" 2>/dev/null || rm -f "$sys/claude-code.json"
  rev=$(printf '%s' "$stamp" | tr -d '"')
  [ "$rev" != null ] || rev=
  printf '%s\n' "$rev" >"$sys/revision"
  ln -s "$(command -v nixos-version)" "$sys/sw/bin/nixos-version"
fi
[ -z "$link" ] || ln -sfn "$sys" "$link"
echo "$sys"
"#;

/// Shared stand-ins installed by burrow_test. What a run runs as the
/// machine's user (through runuser, and so PATH) keeps what
/// a test needs to see under the HOME it runs with, the test's own; what it
/// runs as root, by path, is a link in the test's own bin (`Machine::tool`),
/// and keeps it beside that bin, in the test's dir (T below).
///
/// As the user:
///
/// - runuser runs what it's given as it is, as the machine's user would,
///   with the PATH it's given (these first, then the test's); before a push
///   from the clone WORK it runs
///   the test's hook, WORK.before-push, when there is one (a hook that's to
///   run once removes itself).
/// - nix logs each call to HOME/nix.log, and fails as a failed build does
///   with HOME/nix-down there, or says nothing and goes with
///   HOME/nix-says-nothing there. A system it builds is made of flake.lock,
///   system.nix and claude-code.json, and stamped with the commit it's built
///   from, as a real one is (a README, say, goes into none of them): HEAD's as a run asks for it
///   (WORK#...toplevel, stamped with HEAD), or a commit's as
///   same_as_running does (an --expr with git+file://WORK?rev=COMMIT,
///   stamped with what it forces). It's a dir in T/store, with that
///   flake.lock and claude-code.json in it and a sw/bin/nixos-version that
///   says its stamp. Each
///   tree it builds goes to HOME/built, and one whose flake.lock has a line
///   of HOME/build-breaks in it doesn't build. A VM test's derivation
///   (`eval --raw ...#checks.SYSTEM.NAME.drvPath`) is T/store/HASH-vm-test-
///   run-NAME.drv, HASH of NAME and the commit's flake.lock and
///   checks/NAME.nix, so a commit that changes neither has the same one;
///   HOME/drvs/ keeps which commit each was evaluated on, and an evaluation
///   dies of a signal with HOME/eval-dies there. Built (`DRV^*`), it says
///   what it ran on stdout and stderr both, and fails with HOME/check-fails
///   there, on a commit whose flake.lock has a line of HOME/check-breaks in
///   it, or once, with HOME/check-flaky there; its builder is killed (as an
///   out-of-memory kill has nix say it) once with HOME/check-killed there,
///   and nix itself dies of a signal once with HOME/check-dies there (or
///   exits as a shell or runuser says one, 137, with HOME/check-137); it
///   says HOME/check-says on stderr, when that's there, as a builder's
///   output; it
///   runs HOME/after-check once when that's there (main moving as it ends,
///   say), which may leave another for the next VM test, and
///   HOME/during-check, given NAME, in each one while it's there. Each build of
///   one goes to HOME/vm-tests as NAME COMMIT. Its flake's metadata is
///   WORK/flake.lock's (a lock as `lock` writes one), and `flake update
///   INPUT` locks INPUT to HOME/upstream-INPUT's commit, when there is one,
///   or fails, with HOME/unfetchable-INPUT there.
/// - heavy, which is asked for a slot `--first` with no ceiling of its own
///   (`--timeout 0`), takes one (HOME/nix.log says so), runs HOME/in-slot
///   once when it's there (what happens while it waits: main moving, say),
///   and runs what follows `--`; with HOME/heavy-times-out there it runs
///   nothing and exits 124, as heavy does for a run it stopped at its
///   ceiling.
/// - burrow-update stands in for the program itself (CARGO_BIN_EXE_ isn't
///   a unit test's), doing as `vm-test` does with plain git and nix; with
///   HOME/vm-test-silent there, it exits 0 without saying its derivation.
/// - proj logs each call to HOME/proj.log and says its job's id, unless
///   HOME/proj-down is there: then it fails. A run under a --key whose job
///   is at work (HOME/keys/KEY, `/` as `+`, holds its id) joins it: says
///   that id. Taking the file away is that job ending. `proj lifecycle ID`
///   (not logged) says running while a key's file holds ID, done if not;
///   with HOME/lifecycle-rc there, it says HOME/lifecycle-said (nothing,
///   when that's not there) and exits with that code instead.
/// - claude says its version, the claude-code.json of the system that runs
///   (T/current-system), and answers a prompt (logged in HOME/claude.log)
///   with OK, unless HOME/claude-mute is there.
///
/// As root, each logging what it's asked to T/calls:
///
/// - switch puts T/current-system at the system it's given, keeping the
///   one before (T/previous) for --abort to go back to, and exits with
///   T/switch-rc's code when there is one (1, 3 or 4 changing nothing, as
///   a pre-activation error, a downgrade's and a pending switch's refusals;
///   5 activating and failing); confirm fails with T/confirm-fails there.
///   With T/replaced there (another's switch pending in place of the one
///   they're told), --abort and confirm exit 4 changing nothing; with
///   T/abort-fails there, --abort exits 1 changing nothing.
/// - health snapshots, and compares unhealthy, saying T/unhealthy, when
///   that's there, or healthy, then T/excused when that's there.
/// - notify keeps what it opens (only `--handled`) and closes in T/notices,
///   and each notice's body in T/notice-KEY.
/// - vulnix reports, for a system, each line "COMMIT CVE PACKAGE SCORE" of
///   T/vulnix-db whose commit its flake.lock has; it says T/vulnix-says
///   instead when that's there, and fails with T/vulnix-down there.
/// - curl fetches T/releases/PATH for downloads.example/claude/PATH.
/// - install makes dirs, and copies files, without the owner it's given.
/// - systemd-cat keeps what it's given in T/journal; systemctl lists two
///   timers; boot says T/boot-status; sudo runs what follows `--`.
pub fn bin() -> &'static Path {
    static BIN: OnceLock<tempfile::TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin = tempfile::tempdir().unwrap();
        for (name, text) in [
            (
                "nixos-version",
                "#!/bin/sh\n[ \"$1\" = --configuration-revision ] || exit 9\ncat \"${0%/*}/../../revision\"\n",
            ),
            (
                "runuser",
                r#"#!/bin/sh
[ "$1" = -u ] && [ "$2" = sam ] && [ "$3" = -- ] && [ "$4" = env ] || exit 9
shift 3
case $4 in PATH=*) ;; *) exit 9 ;; esac
if [ "$5 $6 $8" = "git -C push" ] && [ -e "$7.before-push" ]; then
  sh "$7.before-push"
fi
exec "$@"
"#,
            ),
            ("nix", NIX),
            (
                "heavy",
                r#"#!/bin/sh
[ "$1 $2 $3 $4" = "--first --timeout 0 --" ] || exit 9
shift 4
if [ -e "$HOME/heavy-times-out" ]; then
  echo "heavy: timed out after 3600s, stopping command" >&2
  exit 124
fi
echo "slot taken" >>"$HOME/nix.log"
if [ -e "$HOME/in-slot" ]; then sh "$HOME/in-slot"; rm "$HOME/in-slot"; fi
exec "$@"
"#,
            ),
            (
                "burrow-update",
                r#"#!/bin/sh
if [ "$1" = in-slot ]; then
  shift
  echo "in a slot"
  exec nix "$@"
fi
[ "$1" = vm-test ] && [ $# = 4 ] || exit 9
work=$2 main=$3 ref=$4
echo "in a slot"
flock "$work" git -C "$work" fetch -q origin main
if now=$(git -C "$work" rev-parse refs/remotes/origin/main); then
  [ "$now" = "$main" ] || { echo "main moved to $now" >&2; exit 1; }
fi
drv=$(nix eval --raw "$ref.drvPath")
rc=$?
[ $rc -le 128 ] || { echo killed; exit 1; }
[ $rc = 0 ] || exit 1
[ ! -e "$HOME/vm-test-silent" ] || exit 0
echo "drv $drv"
read -r answer
[ "$answer" != skip ] || exit 0
[ "$answer" = build ] || { echo "vm-test: the run's answer was $answer" >&2; exit 3; }
exec nix build --no-link -L --max-jobs 1 "$drv^*" >&2
"#,
            ),
            (
                "proj",
                r#"#!/bin/sh
if [ "$1" = lifecycle ]; then
  if [ -e "$HOME/lifecycle-rc" ]; then
    cat "$HOME/lifecycle-said" 2>/dev/null
    echo "proj: as the test has it" >&2
    exit "$(cat "$HOME/lifecycle-rc")"
  fi
  if cat "$HOME"/keys/* 2>/dev/null | grep -qx "$2"; then echo running; else echo done; fi
  exit 0
fi
printf '%s\n' "$*" >>"$HOME/proj.log"
[ ! -e "$HOME/proj-down" ] || { echo "proj: no slot for it" >&2; exit 1; }
key=
while [ $# -gt 0 ]; do [ "$1" != --key ] || key=$2; shift; done
held="$HOME/keys/$(printf %s "$key" | tr / +)"
[ -z "$key" ] || [ ! -e "$held" ] || exec cat "$held"
id="homelab-$(wc -l <"$HOME/proj.log" | tr -d ' ')"
[ -z "$key" ] || { mkdir -p "$HOME/keys" && echo "$id" >"$held"; }
echo "$id"
"#,
            ),
            (
                "claude",
                r#"#!/bin/sh
case $1 in
  --version) cat "${HOME%/home}/current-system/claude-code.json" 2>/dev/null ;;
  -p) printf '%s\n' "$*" >>"$HOME/claude.log"; [ -e "$HOME/claude-mute" ] || echo OK ;;
  *) exit 9 ;;
esac
"#,
            ),
            (
                "switch",
                r#"#!/bin/sh
T=${0%/*}/..
printf 'switch %s\n' "$*" >>"$T/calls"
case $1 in
  --abort)
    [ ! -e "$T/replaced" ] || { echo "another is pending, not $2" >&2; exit 4; }
    [ ! -e "$T/abort-fails" ] || { echo "revert failed" >&2; exit 1; }
    [ ! -e "$T/previous" ] || ln -sfn "$(cat "$T/previous")" "$T/current-system"
    echo "taken back"
    exit 0 ;;
  --toplevel)
    echo "switching to $2, to confirm within $BURROW_CONFIRM_WITHIN"
    echo "a switch's own words" >&2
    rc=$(cat "$T/switch-rc" 2>/dev/null || echo 0)
    case $rc in 1|3|4) exit "$rc" ;; esac
    readlink -f "$T/current-system" >"$T/previous"
    ln -sfn "$2" "$T/current-system"
    exit "$rc" ;;
esac
exit 9
"#,
            ),
            (
                "confirm",
                r#"#!/bin/sh
T=${0%/*}/..
printf 'confirm %s\n' "$*" >>"$T/calls"
[ ! -e "$T/replaced" ] || { echo "$1 isn't pending" >&2; exit 4; }
echo confirmed
[ ! -e "$T/confirm-fails" ]
"#,
            ),
            (
                "health",
                r#"#!/bin/sh
T=${0%/*}/..
printf 'health %s\n' "$*" >>"$T/calls"
case $1 in
  snapshot) [ ! -e "$T/snapshot-fails" ] && echo healthy >"$2" ;;
  compare)
    [ -e "$2" ] || exit 9
    [ ! -e "$T/unhealthy" ] || { cat "$T/unhealthy"; exit 1; }
    echo healthy; [ ! -e "$T/excused" ] || cat "$T/excused" ;;
  *) exit 9 ;;
esac
"#,
            ),
            (
                "notify",
                r#"#!/bin/sh
T=${0%/*}/..
case $1 in
  open) [ "$2" = --handled ] || exit 9; shift
    printf 'open %s: %s\n' "$2" "$3" >>"$T/notices"; printf '%s\n' "$4" >"$T/notice-$2" ;;
  close) printf 'close %s: %s\n' "$2" "$3" >>"$T/notices" ;;
  *) exit 9 ;;
esac
"#,
            ),
            (
                "vulnix",
                r#"#!/bin/sh
T=${0%/*}/..
[ "$1 $2" = "--closure --json" ] || exit 9
printf 'vulnix %s\n' "$3" >>"$T/calls"
[ ! -e "$T/vulnix-down" ] || exit 1
[ ! -e "$T/vulnix-says" ] || { cat "$T/vulnix-says"; exit 0; }
cat "$T/vulnix-db" 2>/dev/null | {
  printf '['
  sep=
  while read -r rev cve pkg score; do
    grep -qF "$rev" "$3/flake.lock" 2>/dev/null || continue
    printf '%s{"pname": "%s", "affected_by": ["%s"], "cvssv3_basescore": {"%s": %s}}' "$sep" "$pkg" "$cve" "$cve" "$score"
    sep=,
  done
  echo ']'
}
exit 2
"#,
            ),
            (
                "curl",
                r#"#!/bin/sh
T=${0%/*}/..
[ "$1 $2" = "-fsS --max-time" ] || exit 9
printf 'curl %s %s\n' "$3" "$4" >>"$T/calls"
file=$T/releases/${4#https://downloads.example/claude/}
[ -e "$file" ] || { echo "curl: (22) The requested URL returned error: 404" >&2; exit 22; }
if [ "$5" = -o ]; then cp "$file" "$6"; else cat "$file"; fi
"#,
            ),
            (
                "install",
                r#"#!/bin/sh
T=${0%/*}/..
printf 'install %s\n' "$*" >>"$T/calls"
if [ "$1" = -d ]; then mkdir -p "$6"
elif [ "$1" = -D ]; then mkdir -p "$(dirname "$9")" && cp "$8" "$9"
else cp "$7" "$8"; fi
"#,
            ),
            (
                "systemd-cat",
                r#"#!/bin/sh
T=${0%/*}/..
{ printf '%s: ' "$*"; cat; } >>"$T/journal"
"#,
            ),
            (
                "systemctl",
                r#"#!/bin/sh
T=${0%/*}/..
printf 'systemctl %s\n' "$*" >>"$T/calls"
echo "NEXT                        LEFT LAST PASSED UNIT                          ACTIVATES"
echo "Sun 2026-11-01 10:00:00 PST 5min -    -      burrow-events-catch-up.timer burrow-events-catch-up.service"
echo "Mon 2026-11-02 03:00:00 PST 17h  -    -      box-boot-trial.timer         box-boot-trial.service"
echo
echo "2 timers listed."
"#,
            ),
            (
                "boot",
                r#"#!/bin/sh
T=${0%/*}/..
[ "$1" = status ] || exit 9
cat "$T/boot-status" 2>/dev/null || echo "no trial queued"
"#,
            ),
            (
                "sudo",
                r#"#!/bin/sh
T=${0%/*}/..
echo sudo >>"$T/calls"
[ "$1" = -- ] || exit 9
shift
exec "$@"
"#,
            ),
        ] {
            let path = bin.path().join(name);
            burrow_test::executable(&path, text);
        }
        bin
    })
    .path()
}

/// The stand-in `standin`, as the run runs it as root: `name` in the
/// test's own bin, a link to the one every test shares, which keeps what it
/// does beside that bin.
fn tool(dir: &Path, standin: &str, name: &str) -> PathBuf {
    let path = dir.join("bin").join(name);
    std::os::unix::fs::symlink(bin().join(standin), &path).unwrap();
    path
}

pub fn train() -> Train {
    Train {
        repo: "sam/homelab".into(),
        branch: BRANCH.into(),
        settled: "review-settled".into(),
        context: "conary/train".into(),
        steward: "sams-steward".into(),
        first: Some("first".into()),
    }
}

/// A machine's clone of its flake at main, GitHub's copy beside it as a
/// bare repo with one commit on main, and HOST-update's state, with nothing
/// in it yet but its logs and jobs dirs: in a train repo, on a machine
/// without heavy slots or an App.
pub struct Machine {
    pub dir: tempfile::TempDir,
    pub cfg: Config,
}

impl Machine {
    pub fn new() -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_path_buf();
        let home = d.join("home");
        fs::create_dir(&home).unwrap();
        fs::write(
            home.join(".gitconfig"),
            "[user]\n\tname = test\n\temail = test@example.org\n[init]\n\tdefaultBranch = main\n[advice]\n\tdetachedHead = false\n",
        )
        .unwrap();
        fs::create_dir_all(d.join("state/logs")).unwrap();
        fs::create_dir(d.join("state/jobs")).unwrap();
        fs::create_dir(d.join("bin")).unwrap();
        fs::create_dir(d.join("switch")).unwrap();
        let cfg = Config {
            update: "box-update".into(),
            host: "box".into(),
            state: d.join("state"),
            work: d.join("work"),
            user: "sam".into(),
            home: home.to_str().unwrap().into(),
            uid: 1000,
            runuser: bin().join("runuser"),
            path: format!(
                "{}:{}",
                bin().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
            configuration: "box".into(),
            system: "x86_64-linux".into(),
            heavy: None,
            work_limit: None,
            program: bin().join("burrow-update"),
            project: "homelab".into(),
            app: None,
            train: Some(train()),
            covers: None,
            origin: d.join("origin.git").to_str().unwrap().into(),
            flake: d.join("operator"),
            group: "users".into(),
            owner: "Sam".into(),
            manifest: None,
            releases: "https://downloads.example/claude".into(),
            checks: Vec::new(),
            pins: Default::default(),
            within: "15min".into(),
            switch_state: d.join("switch"),
            current_system: d.join("current-system"),
            lock: d.join("update.lock"),
            wake: d.join("state/update-wake.json"),
            timers: vec!["burrow-events-catch-up.timer".into()],
            tools: Tools {
                sudo: tool(&d, "sudo", "sudo"),
                switch: tool(&d, "switch", "box-switch"),
                confirm: tool(&d, "confirm", "box-confirm"),
                boot: None,
                health: tool(&d, "health", "box-health"),
                notify: tool(&d, "notify", "box-notify"),
                vulnix: tool(&d, "vulnix", "vulnix"),
                curl: tool(&d, "curl", "curl"),
                install: tool(&d, "install", "install"),
                logger: tool(&d, "systemd-cat", "systemd-cat"),
                systemctl: tool(&d, "systemctl", "systemctl"),
            },
        };
        let m = Machine { dir, cfg };
        let d = m.dir.path();
        m.git(d, &["init", "-q", "--bare", "origin.git"]);
        m.git(d, &["clone", "-q", "origin.git", "work"]);
        m.commit("flake.lock", "v1");
        m.work(&["push", "-q", "origin", "HEAD:main"]);
        m
    }

    pub fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    /// A file in the user's home, where the stand-ins keep what they did.
    pub fn home(&self, p: &str) -> PathBuf {
        Path::new(&self.cfg.home).join(p)
    }

    /// Each stand-in VM test, as it builds, waits (`secs` at most) until
    /// another is building too, then says how many were in HOME/at-once.
    pub fn waiting_for_company(&self, secs: u32) {
        let running = self.home("running");
        fs::create_dir_all(&running).unwrap();
        fs::write(
            self.home("during-check"),
            format!(
                "touch '{r}/'\"$1\"\ni=0\nwhile [ \"$(ls '{r}' | wc -l)\" -lt 2 ] && [ $i -lt {tries} ]; do sleep 0.1; i=$((i+1)); done\nls '{r}' | wc -l >>'{at}'\nrm '{r}/'\"$1\"\n",
                r = running.display(),
                tries = secs * 10,
                at = self.home("at-once").display(),
            ),
        )
        .unwrap();
    }

    /// git in `at`, as the test, with the machine's user's config.
    pub fn git(&self, at: &Path, args: &[&str]) -> String {
        let out = self.git_at(at).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    pub fn git_at(&self, at: &Path) -> Command {
        let mut c = Command::new("git");
        c.arg("-C")
            .arg(at)
            .env("HOME", &self.cfg.home)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        c
    }

    pub fn work(&self, args: &[&str]) -> String {
        self.git(&self.cfg.work, args)
    }

    pub fn origin(&self, args: &[&str]) -> String {
        self.git(&self.path("origin.git"), args)
    }

    /// `file` holding `text`, committed in the clone with HOST-update's word
    /// on what it passed.
    pub fn commit(&self, file: &str, text: &str) {
        let path = self.cfg.work.join(file);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, format!("{text}\n")).unwrap();
        self.work(&["add", file]);
        self.work(&[
            "commit",
            "-qm",
            &format!("{file}: {text}"),
            "-m",
            "Pushed by box-update after the build and the VM tests passed.",
        ]);
    }

    /// `file` holding `text`, committed on GitHub's `branch` from a clone of
    /// its own (`by`), and pushed there: its new head.
    pub fn pushed(&self, by: &str, branch: &str, file: &str, text: &str) -> String {
        let other = self.path(by);
        let _ = fs::remove_dir_all(&other);
        let origin = self.path("origin.git");
        self.git(
            self.dir.path(),
            &["clone", "-q", "-b", branch, origin.to_str().unwrap(), by],
        );
        let path = other.join(file);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, format!("{text}\n")).unwrap();
        self.git(&other, &["add", file]);
        self.git(&other, &["commit", "-qm", &format!("{file}: {text}")]);
        self.git(
            &other,
            &["push", "-q", "--force", "origin", &format!("HEAD:{branch}")],
        );
        self.git(&other, &["rev-parse", "HEAD"])
    }

    /// main moving on GitHub, as another PR's landing would.
    pub fn landed(&self, file: &str, text: &str) {
        self.pushed("other", "main", file, text);
    }

    /// The clone as a run leaves it when it begins: at GitHub's
    /// main.
    pub fn at_main(&self) -> String {
        self.work(&["fetch", "-q", "origin", "main"]);
        self.work(&["checkout", "-q", "-B", "update", "origin/main"]);
        self.work(&["reset", "-q", "--hard", "origin/main"]);
        self.head()
    }

    pub fn head(&self) -> String {
        self.work(&["rev-parse", "HEAD"])
    }

    /// GitHub's main.
    pub fn main(&self) -> String {
        self.origin(&["rev-parse", "refs/heads/main"])
    }

    /// Whether the clone has `commit`.
    pub fn has(&self, commit: &str) -> bool {
        self.git_at(&self.cfg.work)
            .args(["cat-file", "-e", &format!("{commit}^{{tree}}")])
            .output()
            .unwrap()
            .status
            .success()
    }

    /// Whether the clone is as it was: at `at`, with nothing half done
    /// (a merge or a rebase) and nothing changed.
    pub fn left_at(&self, at: &str) -> bool {
        let git = self.cfg.work.join(".git");
        self.head() == at
            && !git.join("MERGE_HEAD").exists()
            && !git.join("rebase-merge").exists()
            && !git.join("rebase-apply").exists()
            && self.work(&["status", "--porcelain"]).is_empty()
    }

    /// What HOST-update recorded in its state file `name`, when there is
    /// one.
    pub fn recorded(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.cfg.state.join(name))
            .ok()
            .map(|s| s.trim_end().to_string())
    }

    /// What a stand-in kept in HOME/`name`: nothing when it kept nothing.
    pub fn kept(&self, name: &str) -> String {
        fs::read_to_string(self.home(name)).unwrap_or_default()
    }
}

pub fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

/// GitHub's list of open PRs: each one's number, head and head's repo.
/// GitHub taking the train's label on any of its PRs (`train::first`).
pub fn takes_labels(gh: &mut burrow_github::fake::Fake) {
    gh.on(
        "POST",
        "repos/sam/homelab/issues/",
        vec![burrow_github::fake::ok(200, json!([]), &[])],
    );
}

/// Its open PRs, as GitHub lists them: none labelled.
pub fn listed(prs: &[(u64, String, Value)]) -> Value {
    prs.iter()
        .map(|(n, sha, repo)| {
            let repo = if repo.is_null() {
                Value::Null
            } else {
                json!({"full_name": repo})
            };
            json!({"number": n, "head": {"sha": sha, "ref": BRANCH, "repo": repo}})
        })
        .collect()
}

/// GitHub's rate limit spent until `reset`, as a REST call is answered.
pub fn limited(reset: u64) -> Result<Response, Failed> {
    let reset = reset.to_string();
    burrow_github::fake::ok(
        403,
        json!({"message": "API rate limit exceeded for installation"}),
        &[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", &reset),
        ],
    )
}

/// GitHub's rate limit spent until `reset`, as a GraphQL query is answered.
pub fn limited_query(reset: u64) -> Result<Response, Failed> {
    let reset = reset.to_string();
    burrow_github::fake::ok(
        200,
        json!({"errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}]}),
        &[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", &reset),
        ],
    )
}

/// A scripted GitHub (`gh`) on the test's own clock, which says `now`.
#[derive(Default)]
pub struct Clocked {
    pub gh: burrow_github::fake::Fake,
    pub now: u64,
}

impl burrow_github::Api for Clocked {
    fn request(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<Response, Failed> {
        self.gh.request(method, path, body, etag)
    }

    fn now(&self) -> u64 {
        self.now
    }

    fn pause(&mut self, secs: u64) {
        self.gh.pause(secs);
    }
}

impl Machine {
    /// What its handler's wake file books, as JSON: null with no file.
    pub fn booked(&self) -> Value {
        fs::read(&self.cfg.wake)
            .map(|b| serde_json::from_slice(&b).unwrap())
            .unwrap_or(Value::Null)
    }

    /// Its handler's wake file, booking its run for `at`.
    pub fn book(&self, at: u64) {
        fs::write(&self.cfg.wake, json!({"": at}).to_string()).unwrap();
    }
}

/// GitHub gone, as gh says it.
pub fn down() -> Result<Response, Failed> {
    Err(Failed {
        why: "gh: error connecting to api.github.com".into(),
        transient: true,
    })
}

/// GraphQL's answer for a PR whose head is `head`, with these checks; with
/// `more`, they have a page more.
pub fn checked(head: &str, checks: &[Value], more: bool) -> Value {
    let (suites, contexts): (Vec<&Value>, Vec<&Value>) =
        checks.iter().partition(|c| c["__typename"] == "CheckSuite");
    let suites: Vec<Value> = suites
        .into_iter()
        .map(|s| json!({"conclusion": s["conclusion"]}))
        .collect();
    json!({"data": {"repository": {"pullRequest": {"headRefOid": head, "commits": {"nodes": [{"commit": {
        "statusCheckRollup": {"contexts": {"pageInfo": {"hasNextPage": more}, "nodes": contexts}},
        "checkSuites": {"pageInfo": {"hasNextPage": false}, "nodes": suites}}}]}}}}})
}

/// A flake.lock with each of `inputs` locked to its commit, a node to a
/// line, as nix's stand-in reads it and bumps it (`bin`).
pub fn lock(inputs: &[(&str, &str)]) -> String {
    let root: Vec<String> = inputs
        .iter()
        .map(|(i, _)| format!("\"{i}\": \"{i}\""))
        .collect();
    let mut lines = vec![format!(
        "{{\"nodes\": {{\n\"root\": {{\"inputs\": {{{}}}}}",
        root.join(", ")
    )];
    for (i, rev) in inputs {
        lines.push(format!("\"{i}\": {{\"locked\": {{\"rev\": \"{rev}\"}}}}"));
    }
    lines.join(",\n") + "\n}}"
}

impl Machine {
    /// The machine as a run finds it, outside a train with one VM test,
    /// vm: main's flake locking `inputs`, built and running, stamped with
    /// main, and the operator's checkout of it at main.
    pub fn running_main(inputs: &[(&str, &str)]) -> Machine {
        let mut m = Machine::new();
        m.cfg.train = None;
        m.cfg.checks = vec!["vm".into()];
        m.commit("flake.lock", &lock(inputs));
        m.work(&["push", "-q", "origin", "HEAD:main"]);
        m.at_main();
        let system = crate::running::build(&m.cfg).unwrap();
        m.runs(&system);
        m.git(m.dir.path(), &["clone", "-q", "origin.git", "operator"]);
        fs::remove_file(m.home("built")).unwrap();
        fs::remove_file(m.home("nix.log")).unwrap();
        m
    }

    /// The machine, running `system`.
    pub fn runs(&self, system: &str) {
        let _ = fs::remove_file(&self.cfg.current_system);
        std::os::unix::fs::symlink(system, &self.cfg.current_system).unwrap();
    }

    /// The system it runs.
    pub fn running(&self) -> String {
        fs::canonicalize(&self.cfg.current_system)
            .unwrap()
            .to_str()
            .unwrap()
            .into()
    }

    /// A system of its own, stamped `rev`, that no build made: one someone
    /// switched to by hand.
    pub fn system(&self, name: &str, rev: &str) -> String {
        let sys = self.path("store").join(format!("{name}-nixos-system"));
        fs::create_dir_all(sys.join("sw/bin")).unwrap();
        fs::write(sys.join("revision"), format!("{rev}\n")).unwrap();
        symlink(
            bin().join("nixos-version"),
            sys.join("sw/bin/nixos-version"),
        )
        .unwrap();
        sys.to_str().unwrap().into()
    }

    /// `input` upstream, at `rev`: what a bump brings in.
    pub fn upstream(&self, input: &str, rev: &str) {
        fs::write(self.home(&format!("upstream-{input}")), rev).unwrap();
    }

    /// `name` in the test's dir, where what the run runs as root keeps
    /// what it did (`bin`): nothing when it kept nothing.
    pub fn did(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// What the last run kept in status.json.
    pub fn status(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.cfg.state.join("status.json")).unwrap()).unwrap()
    }
}
