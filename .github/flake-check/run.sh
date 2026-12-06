# Only bootstrap glue. The policy lives in crates/burrow-flake-check.
# Build (or substitute from the build store) the workflow's pinned runner
# package with Nix, keeping its store path rooted while it runs. Never reuse
# an executable a preceding step could have left in RUNNER_TEMP.
# Exit 2 on any bootstrap failure before the runner starts so callers never
# confuse a bootstrap/infrastructure failure with an explicit check/flake
# failure (exit 1 from burrow-flake-check).
set -eo pipefail
trap 'exit 2' ERR
here=$(cd -- "${BASH_SOURCE[0]%/*}" && pwd)
repo=$(cd -- "$here/../.." && pwd)
work=$(mktemp -d "$RUNNER_TEMP/runner.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
started=$SECONDS
build_runner() {
  nix build --extra-experimental-features 'nix-command flakes' --no-update-lock-file --out-link "$work/runner" "$repo#burrow-flake-check"
}
dropped=0
delays=(3 10 25)
upstream_try=0
while true; do
  if build_runner 2>"$work/runner.err"; then
    cat "$work/runner.err" >&2
    break
  fi
  cat "$work/runner.err" >&2
  grep -qE 'is required, but there is no substituter that can build it|some substitutes for the outputs of derivation .* failed|disabling binary cache ' "$work/runner.err" || exit 2
  url=${BUILDS_SUBSTITUTER:-}; url=${url%%\?*}; url=${url%/}
  if [ "$dropped" = 0 ] && [ -n "$url" ] && URL="$url" awk '
    BEGIN { u = ENVIRON["URL"]; q = sprintf("%c", 39); u1 = q u q; u2 = q u "/" q }
    index($0, "copying path " q) == 1 && (index($0, " from " u1) || index($0, " from " u2)) && split($0, p, q) >= 4 { c[p[2]] = 1 }
    index($0, "error: path " q) == 1 && index($0, " is required, but there is no substituter that can build it") && split($0, p, q) >= 2 && c[p[2]] { f = 1; exit 0 }
    index($0, "disabling binary cache " u1) || index($0, "disabling binary cache " u2) ||
      index($0, "substituter " u1 " is ") || index($0, "substituter " u2 " is ") ||
      index($0, "unable to download " q u "/") || index($0, "unable to download " u1) ||
      (index($0, "NAR for ") && (index($0, "fetched from " u1 " is incomplete") || index($0, "fetched from " u2 " is incomplete"))) { f = 1; exit 0 }
    END { exit !f }
  ' "$work/runner.err"; then
    rest=()
    for s in $(nix config show substituters 2>/dev/null || true); do
      u=${s%%\?*}; u=${u%/}
      [ "$u" = "$url" ] || rest+=("$s")
    done
    echo "substituter '$url' failed during substitution; dropping it and retrying without it" >&2
    export NIX_CONFIG="${NIX_CONFIG:+$NIX_CONFIG$'\n'}substituters = ${rest[*]}"$'\n'"extra-substituters ="
    export BUILDS_DROPPED=1
    dropped=1
    continue
  fi
  [ "$upstream_try" -lt "${#delays[@]}" ] || exit 2
  sleep "${delays[$upstream_try]}"
  upstream_try=$((upstream_try + 1))
done
[ -x "$work/runner/bin/burrow-flake-check" ] || exit 2
printf 'flake-check: built runner in %ss\n' "$((SECONDS - started))"
trap - ERR
"$work/runner/bin/burrow-flake-check" "$@"
