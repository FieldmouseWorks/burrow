# Self-tests proving lib/burrow-alignment.py passes aligned and minimal trees
# and fails closed on workflow SHA drift, floating workflow refs, hardcoded
# flake.nix rev= pins, drifted house:* blocks, and malformed markers.
{ pkgs, ... }:
pkgs.runCommand "house-alignment-check" { nativeBuildInputs = [ pkgs.python3 ]; } ''
  script=${../lib/burrow-alignment.py}
  house=${../house}
  sha=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
  other=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb

  expect_pass() {
    local dir="$1"
    if ! python3 "$script" "$dir" "$house" >"$TMPDIR/out" 2>&1; then
      echo "expected pass for $dir, got failure:"
      cat "$TMPDIR/out"
      exit 1
    fi
  }

  expect_fail() {
    local dir="$1" pattern="$2"
    if python3 "$script" "$dir" "$house" >"$TMPDIR/out" 2>&1; then
      echo "expected failure matching '$pattern' for $dir, got pass"
      exit 1
    fi
    if ! grep -Fq "$pattern" "$TMPDIR/out"; then
      echo "failure output for $dir missing '$pattern':"
      cat "$TMPDIR/out"
      exit 1
    fi
  }

  # 1. Aligned project with matching workflow SHA and verbatim house:rules block.
  mkdir -p "$TMPDIR/aligned/.github/workflows"
  printf '{\n  inputs.burrow.url = "git+https://github.com/FieldmouseWorks/burrow?shallow=1";\n}\n' >"$TMPDIR/aligned/flake.nix"
  printf '{"nodes":{"burrow":{"locked":{"rev":"%s"}}}}\n' "$sha" >"$TMPDIR/aligned/flake.lock"
  printf 'jobs:\n  check:\n    uses: FieldmouseWorks/burrow/.github/workflows/flake-check.yml@%s # main\n' "$sha" >"$TMPDIR/aligned/.github/workflows/flake.yml"
  cp "$house/rules.md" "$TMPDIR/aligned/AGENTS.md"
  expect_pass "$TMPDIR/aligned"

  # 2. Bare fixture tree (no flake.lock, workflows, or AGENTS.md).
  mkdir -p "$TMPDIR/bare"
  expect_pass "$TMPDIR/bare"

  # 3. Workflow SHA disagrees with flake.lock.
  cp -r "$TMPDIR/aligned" "$TMPDIR/drift-sha"
  chmod -R u+w "$TMPDIR/drift-sha"
  printf 'jobs:\n  check:\n    uses: FieldmouseWorks/burrow/.github/workflows/flake-check.yml@%s # main\n' "$other" >"$TMPDIR/drift-sha/.github/workflows/flake.yml"
  expect_fail "$TMPDIR/drift-sha" "disagrees with flake.lock"

  # 4. Floating workflow @main ref.
  cp -r "$TMPDIR/aligned" "$TMPDIR/floating-ref"
  chmod -R u+w "$TMPDIR/floating-ref"
  printf 'jobs:\n  check:\n    uses: FieldmouseWorks/burrow/.github/actions/house@main\n' >"$TMPDIR/floating-ref/.github/workflows/house.yml"
  expect_fail "$TMPDIR/floating-ref" "disagrees with flake.lock"

  # 5. Hardcoded rev= in flake.nix.
  cp -r "$TMPDIR/aligned" "$TMPDIR/hardcoded-rev"
  chmod -R u+w "$TMPDIR/hardcoded-rev"
  printf '{\n  inputs.burrow.url = "git+https://github.com/FieldmouseWorks/burrow?shallow=1&rev=%s";\n}\n' "$sha" >"$TMPDIR/hardcoded-rev/flake.nix"
  expect_fail "$TMPDIR/hardcoded-rev" "must not hardcode rev="

  # 6. Drifted AGENTS.md house:rules block.
  cp -r "$TMPDIR/aligned" "$TMPDIR/drift-house"
  chmod -R u+w "$TMPDIR/drift-house"
  sed -i 's/Fix root causes/Mask symptoms/' "$TMPDIR/drift-house/AGENTS.md"
  expect_fail "$TMPDIR/drift-house" "drifted"

  # 7. Unclosed house:prs begin marker.
  cp -r "$TMPDIR/aligned" "$TMPDIR/unclosed"
  chmod -R u+w "$TMPDIR/unclosed"
  printf '\n<!-- house:prs v1 begin. -->\n## Pull requests\n' >>"$TMPDIR/unclosed/AGENTS.md"
  expect_fail "$TMPDIR/unclosed" "unclosed house:prs"

  touch $out
''
