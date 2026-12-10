# flake-gate (tools/flake-gate): a repo's CI gate step, run as its CI runs it,
# with GitHub stood in for. And burrow's own gate, as flake-gate runs it here and
# CI runs it there: the shared workflow's own script, evaluating apart.
#
#   bash tests/flake-gate.sh BURROW-SOURCE   (flake-gate, yq and git on PATH)
# GitHub expressions are written as they are, unexpanded.
# shellcheck disable=SC2016
set -euo pipefail
burrow=$1
tmp=$(mktemp -d)
export HOME=$tmp
git() { command git -c user.name=gate -c user.email=gate@example.org -c init.defaultBranch=main "$@"; }
fail() { echo "FAILED: $*"; exit 1; }

# A repo with these workflows (a caller's flake.yml and, given, a local
# flake-check.yml), committed.
repo() {
  local d
  d=$(mktemp -d "$tmp/repo.XXXXXX")
  mkdir -p "$d/.github/workflows" "$d/sub"
  printf '%s\n' "$1" > "$d/.github/workflows/flake.yml"
  [ -z "${2-}" ] || printf '%s\n' "$2" > "$d/.github/workflows/flake-check.yml"
  git -C "$d" init -q && git -C "$d" add . && git -C "$d" commit -qm workflows
  echo "$d"
}
shared() {
  cat <<WF
on:
  workflow_call:
    inputs:
      build-skip: { type: string, default: '' }
      eval-apart: { type: boolean, default: false }
      runner: { type: string, default: ubuntu-latest }
      quiet: { type: boolean }
jobs:
  check:
    steps:
      - uses: actions/checkout@0000000000000000000000000000000000000000
      - id: gate
        shell: bash
        env:
          SKIP: \${{ inputs.build-skip }}
          APART: \${{inputs.eval-apart}}
          QUIET: \${{ inputs.quiet }}
${1-}
        run: |
          echo "\$APART|\$SKIP|\$QUIET|\$PWD" > "\$GATE_OUT"
          test -d "\$RUNNER_TEMP"
${2-}
WF
}
caller() {
  printf 'jobs:\n  check:\n    uses: %s\n%s\n' "$1" "${2-}"
}

# Run in a subdirectory: the gate runs at the top, with the caller's inputs
# or the workflow's defaults, as GitHub gives them.
d=$(repo "$(caller ./.github/workflows/flake-check.yml '    with: { eval-apart: true, build-skip: "vm x" }')" "$(shared)")
(cd "$d/sub" && GATE_OUT=$tmp/out flake-gate) || fail "a gate that passes failed"
[ "$(cat "$tmp/out")" = "true|vm x|false|$d" ] || fail "ran with $(cat "$tmp/out")"
d=$(repo "$(caller ./.github/workflows/flake-check.yml)" "$(shared)")
(cd "$d" && GATE_OUT=$tmp/out flake-gate) || fail "a gate that passes failed"
[ "$(cat "$tmp/out")" = "false||false|$d" ] || fail "ran with defaults $(cat "$tmp/out")"

# GitHub's shell: bash is -eo pipefail, so a failed command anywhere in a
# pipeline fails the gate.
d=$(repo "$(caller ./.github/workflows/flake-check.yml)" "$(shared "" '          false | true')")
if (cd "$d" && GATE_OUT=$tmp/out flake-gate); then fail "a pipeline that failed passed"; fi

# The workflow another repo names, at the branch, tag or commit it names,
# through git with no login (a stand-in for GitHub, in place of its URL).
remote=$(mktemp -d "$tmp/remote.XXXXXX")
mkdir -p "$remote/.github/workflows"
shared > "$remote/.github/workflows/flake-check.yml"
git -C "$remote" init -q && git -C "$remote" add . && git -C "$remote" commit -qm v1 && git -C "$remote" tag v1
pinned=$(git -C "$remote" rev-parse HEAD)
# main moves on, with a gate that fails, so only the named ref's passes.
shared "" '          false' > "$remote/.github/workflows/flake-check.yml"
git -C "$remote" commit -qam v2
git -C "$remote" config uploadpack.allowAnySHA1InWant true
git config --global url."file://$remote".insteadOf https://github.com/o/burrow
for ref in "$pinned" v1; do
  d=$(repo "$(caller "o/burrow/.github/workflows/flake-check.yml@$ref" '    with: { build-skip: vm }')")
  (cd "$d" && GATE_OUT=$tmp/out flake-gate) || fail "a workflow named by $ref failed"
  [ "$(cat "$tmp/out")" = "false|vm|false|$d" ] || fail "ran $ref with $(cat "$tmp/out")"
  (cd "$d" && flake-gate --print) | grep -x 'env: SKIP=vm' > /dev/null || fail "printed $ref wrong"
done
d=$(repo "$(caller o/burrow/.github/workflows/flake-check.yml@main)")
if (cd "$d" && GATE_OUT=$tmp/out flake-gate); then fail "ran another ref's gate than main's"; fi

# A gate step that runs the gate's own files (its TOOLS) runs them as the
# workflow's commit has them: this repo's own, or the named repo's at the
# ref it names.
tools_wf() { shared '          TOOLS: ${{ github.workspace }}/.flake-check/.github/flake-check' '          bash "$TOOLS/run.sh" run'; }
run_file() { mkdir -p "$1/.github/flake-check" && printf 'echo "%s $* $PWD" >> "$GATE_OUT"\n' "$2" > "$1/.github/flake-check/run.sh"; }
d=$(repo "$(caller ./.github/workflows/flake-check.yml)" "$(tools_wf)")
run_file "$d" local && git -C "$d" add . && git -C "$d" commit -qm tools
(cd "$d" && GATE_OUT=$tmp/out flake-gate) || fail "a gate that runs its files failed"
[ "$(tail -n 1 "$tmp/out")" = "local run $d" ] || fail "ran its files as $(cat "$tmp/out")"
(cd "$d" && flake-gate --print) > "$tmp/print"
grep -qx "env: TOOLS=$d/.github/flake-check" "$tmp/print" || fail "printed its files' place as $(grep TOOLS "$tmp/print")"
tools=$(mktemp -d "$tmp/tools.XXXXXX")
mkdir -p "$tools/.github/workflows"
tools_wf > "$tools/.github/workflows/flake-check.yml"
run_file "$tools" v1
git -C "$tools" init -q && git -C "$tools" add . && git -C "$tools" commit -qm v1 && git -C "$tools" tag v1
run_file "$tools" v2
git -C "$tools" commit -qam v2
git config --global url."file://$tools".insteadOf https://github.com/o/tools
d=$(repo "$(caller o/tools/.github/workflows/flake-check.yml@v1)")
(cd "$d" && GATE_OUT=$tmp/out flake-gate) || fail "a named workflow that runs its files failed"
[ "$(tail -n 1 "$tmp/out")" = "v1 run $d" ] || fail "ran v1's files as $(cat "$tmp/out")"

# The runner is delivered from the pinned workflow commit's flake via Nix,
# never from the caller's checkout, compiler.nix, or deleted gate.sh.
[ ! -e "$burrow/.github/flake-check/compiler.nix" ] || fail "compiler.nix still exists"
[ ! -e "$burrow/.github/flake-check/gate.sh" ] || fail "gate.sh still exists"
[ -z "${FLAKE_CHECK_RUNNER-}" ] || [ -x "$FLAKE_CHECK_RUNNER/bin/burrow-flake-check" ] || fail "FLAKE_CHECK_RUNNER has no burrow-flake-check binary"
printf '{ # pinned workflow flake\n}\n' > "$tools/flake.nix"
printf '{ }\n' > "$tools/flake.lock"
mkdir -p "$tools/lib" "$tools/crates/burrow-flake-check/src"
printf '# pinned lib\n' > "$tools/lib/project.nix"
printf 'fn main() {}\n' > "$tools/crates/burrow-flake-check/src/main.rs"
cp "$burrow/.github/flake-check/run.sh" "$tools/.github/flake-check/"
# Stand in for `nix build` to verify the exact invocation and that the pinned
# workflow commit's flake (never the caller's) is built and rooted, and all
# subcommand arguments are forwarded to `burrow-flake-check`.
mkdir -p "$tmp/fake-runner/bin" "$tmp/bootstrap-bin"
printf '#!%s\nprintf "nix runner %%s\\n" "$*"\n' "$(command -v bash)" > "$tmp/fake-runner/bin/burrow-flake-check"
chmod +x "$tmp/fake-runner/bin/burrow-flake-check"
printf '#!%s\n' "$(command -v bash)" > "$tmp/bootstrap-bin/nix"
cat >> "$tmp/bootstrap-bin/nix" <<'NIX_STUB'
set -e
[ "$#" = 7 ]
[ "$1" = build ]
[ "$2" = --extra-experimental-features ]
[ "$3" = 'nix-command flakes' ]
[ "$4" = --no-update-lock-file ]
[ "$5" = --out-link ]
[ -d "${6%/*}" ]
repo=${7%#burrow-flake-check}
[ "$7" = "$repo#burrow-flake-check" ]
grep -q 'pinned workflow flake' "$repo/flake.nix"
test -f "$repo/flake.lock"
test -f "$repo/lib/project.nix"
ln -s "$FAKE_RUNNER" "$6"
NIX_STUB
chmod +x "$tmp/bootstrap-bin/nix"
export PATH="$tmp/bootstrap-bin:$PATH"
git -C "$tools" add . && git -C "$tools" commit -qm rust && git -C "$tools" tag rust
# Caller sources with the same path must not supply the remote's runner.
d=$(repo "$(caller o/tools/.github/workflows/flake-check.yml@rust)")
printf '{ # caller flake\n}\n' > "$d/flake.nix"
(cd "$d" && FAKE_RUNNER="$tmp/fake-runner" GATE_OUT=$tmp/out flake-gate) > "$tmp/rust" || fail "the pinned Nix runner wasn't built"
grep -qx 'nix runner run' "$tmp/rust" || fail "ran another runner: $(cat "$tmp/rust")"

# What it can't run as GitHub would, it refuses, and runs nothing.
refused() {
  rm -f "$tmp/out"
  if (cd "$1" && GATE_OUT=$tmp/out flake-gate 2> "$tmp/err"); then fail "ran $2"; fi
  [ ! -e "$tmp/out" ] || fail "ran some of $2"
  grep -q "$3" "$tmp/err" || fail "$2: $(cat "$tmp/err")"
}
refused "$(repo "$(caller ./.github/workflows/flake-check.yml)" "$(shared '          EVENT: ${{ github.event_name }}')")" \
  "an env that isn't an input" 'env EVENT is'
refused "$(repo "$(caller ./.github/workflows/flake-check.yml)" "$(shared '          V: ${{ vars.V }}')")" \
  "an Actions variable but the build store's" 'env V is'
refused "$(repo "$(caller ./.github/workflows/flake-check.yml)" "$(shared '          NONE: ${{ inputs.none }}')")" \
  "an input the workflow doesn't have" "input none, which the workflow doesn't have"
refused "$(repo "$(caller ./.github/workflows/flake-check.yml)" "$(shared '          OS: ${{ matrix.os }}')")" \
  "a matrix value that isn't the leg" 'env OS is matrix.os'
refused "$(repo "$(caller ./.github/workflows/flake-check.yml)" "$(shared | sed 's/shell: bash/shell: sh/')")" \
  "a step that isn't bash" "isn't shell: bash"
refused "$(repo "$(caller ./.github/workflows/flake-check.yml)" "$(tools_wf)")" \
  "a gate whose files aren't there" "there's no .github/flake-check/run.sh beside it"
refused "$(repo "$(printf 'jobs:\n  one:\n    uses: %s\n  two:\n    uses: %s\n' \
  ./.github/workflows/flake-check.yml ./.github/workflows/flake-check.yml)" "$(shared)")" \
  "two gates, neither of them check" "several and none of them named check"
refused "$(repo "jobs: {}" "$(shared)")" "no gate" "no one job calling flake-check.yml"
# Of several calls, check's: the gate a repo's PRs and default branch run,
# whatever its train's call beside it passes.
d=$(repo "$(caller ./.github/workflows/flake-check.yml '    with: { eval-apart: true }')
  train:
    uses: ./.github/workflows/flake-check.yml
    with: { build-skip: other }" "$(shared)")
(cd "$d" && GATE_OUT=$tmp/out flake-gate) || fail "check's gate of two failed"
[ "$(cat "$tmp/out")" = "true||false|$d" ] || fail "ran another call's gate: $(cat "$tmp/out")"

# burrow's own: CI's inputs, and the shared workflow's single-job gate step
# (`burrow-flake-check run`: plan + build + join).
d=$(mktemp -d "$tmp/burrow.XXXXXX")
cp -r "$burrow/.github" "$d/"
mkdir "$d/crates"
cp -r "$burrow/crates/burrow-flake-check" "$d/crates/"
chmod -R u+w "$d"
git -C "$d" init -q && git -C "$d" add . && git -C "$d" commit -qm burrow
(cd "$d" && flake-gate --print) > "$tmp/print"
yq '.jobs.check.steps[] | select(.id == "gate") | .run' "$d/.github/workflows/flake-check.yml" > "$tmp/step"
diff <(grep -vE '^(workflow|env): ' "$tmp/print") "$tmp/step" || fail "flake-gate runs another script than CI's gate step"
# Its files, from the checkout the workflow came from.
grep -qx "env: TOOLS=$d/.github/flake-check" "$tmp/print" || fail "burrow's gate runs its files from $(grep TOOLS "$tmp/print")"
[ -f "$d/.github/flake-check/run.sh" ] && [ -f "$d/crates/burrow-flake-check/src/plan.rs" ] || fail "burrow's gate has no files to run"
# Stage 2 single-job mode runs `burrow-flake-check run` (plan + build + join).
grep -q 'run.sh" run' "$tmp/print" || fail "burrow's gate does not invoke run.sh run: $(cat "$tmp/print")"
# It skips no check: the train counts no result that skipped one, and the
# agents test, which needs nested KVM, is a proof, not a check.
grep -qx 'env: SKIP=' "$tmp/print" || fail "burrow's gate skips $(grep SKIP "$tmp/print")"
# No build store on a desk: its variables are empty, as GitHub gives them
# unset.
grep -qx "env: BUILDS=" "$tmp/print" || fail "flake-gate names a build store: $(grep BUILDS "$tmp/print")"
grep -qx "env: BUILDS_SUBSTITUTER=" "$tmp/print" || fail "flake-gate names a substituter: $(grep BUILDS_SUBSTITUTER "$tmp/print")"
grep -qx "env: BURROW_BUILDS_PUBLIC_KEY=" "$tmp/print" || fail "flake-gate names a build store key: $(grep BURROW_BUILDS_PUBLIC_KEY "$tmp/print")"
echo "flake-gate: ok"
