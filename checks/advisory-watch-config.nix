# advisory-watch as the example machine runs it, with two packages declared
# not affected: the config built into it reads (a field the binary doesn't
# know fails it), and a report, which only reads, has nothing yet. The
# whitelist it hands vulnix, read by vulnix's own code, holds each entry's
# CVEs for every version of its package and for nothing else; an entry with
# a version in its name, no CVEs or no reason fails the binary. Its rules
# are crates/burrow-deps's advisory-watch tests.
{ self, pkgs, system, ... }:
let
  why = "a web app's plugin that shares the name";
  # A reason a whitelist could break on: quotes, a backslash, and a line
  # that reads as a table of its own.
  odd = "say \"hi\"\\\n[\"x\"]";
  machine = self.nixosConfigurations.example.extendModules {
    modules = [
      {
        burrow.updates.advisories.notAffected = [
          { package = "gizmo"; cves = [ "CVE-2099-0002" "CVE-2099-0001" ]; reason = why; }
          { package = "orc-tools"; cves = [ "CVE-2099-0005" ]; reason = odd; }
        ];
      }
    ];
  };
  watch = machine.config.systemd.services.advisory-watch.serviceConfig.ExecStart;
  # The config file the wrapper passes advisory-watch.
  config = ''"$(grep -a -o -m1 '/nix/store/[a-z0-9]*-advisory-watch\.json' ${watch})"'';
  bare = "${self.packages.${system}.burrow-deps}/bin/advisory-watch";
  # The vulnix the module runs, as a library.
  python = machine.pkgs.python3.withPackages (ps: [ (ps.toPythonModule machine.pkgs.vulnix) ]);
  # What vulnix leaves reported, through its own whitelist code (main.py
  # loads each --whitelist with Whitelist.load and filters with find).
  matches = pkgs.writeText "vulnix-matches.py" ''
    import sys

    from vulnix.derivation import Derive
    from vulnix.vulnerability import Vulnerability
    from vulnix.whitelist import Whitelist

    with open(sys.argv[1], "rb") as f:
        whitelist = Whitelist.load(f)


    def left(name, cves):
        found = whitelist.find(Derive(name=name), {Vulnerability(c) for c in cves})
        return sorted(v.cve_id for v in found.report)


    listed = ["CVE-2099-0001", "CVE-2099-0002"]
    for version in ["1.98.1", "1.99.1-x86_64-unknown-linux-gnu", "1.100.0"]:
        got = left("gizmo-" + version, listed + ["CVE-2099-0003"])
        assert got == ["CVE-2099-0003"], (version, got)
    for name in ["gizmo-tools-1.98.1", "gadget-1.98.1"]:
        got = left(name, listed)
        assert got == listed, (name, got)
    assert left("orc-tools-0.4.40", ["CVE-2099-0005"]) == []
    assert left("orc-tools-0.4.40", ["CVE-2099-0001"]) == ["CVE-2099-0001"]
    assert whitelist["gizmo"].cve == set(listed), whitelist["gizmo"].cve
    assert whitelist["orc-tools"].comment == [sys.argv[2]], whitelist["orc-tools"].comment
    print("vulnix holds each entry for every version of its package, and nothing else")
  '';
in pkgs.runCommand "advisory-watch-config-check" { nativeBuildInputs = [ pkgs.jq ]; } ''
  got=$(${watch} report 2>err) || { echo "advisory-watch report failed (exit $?): $(cat err)"; exit 1; }
  [ "$got" = "nothing seen yet" ] || { echo "advisory-watch report said: $got"; exit 1; }

  jq -e --arg why ${pkgs.lib.escapeShellArg why} --arg odd ${pkgs.lib.escapeShellArg odd} '.notAffected == [
    {package: "gizmo", cves: ["CVE-2099-0002", "CVE-2099-0001"], reason: $why},
    {package: "orc-tools", cves: ["CVE-2099-0005"], reason: $odd}
  ]' ${config} >/dev/null || { echo "the config's notAffected: $(jq -c .notAffected ${config})"; exit 1; }

  ${watch} not-affected >not-affected.toml 2>err \
    || { echo "advisory-watch not-affected failed (exit $?): $(cat err)"; exit 1; }
  cat >expected.toml <<'EOF'
  ["gizmo"]
  cve = ["CVE-2099-0001", "CVE-2099-0002"]
  comment = ["a web app's plugin that shares the name"]

  ["orc-tools"]
  cve = ["CVE-2099-0005"]
  comment = ["say \"hi\"\\\u000A[\"x\"]"]
  EOF
  diff -u expected.toml not-affected.toml || { echo "advisory-watch not-affected said otherwise"; exit 1; }
  ${python}/bin/python3 -I ${matches} not-affected.toml ${pkgs.lib.escapeShellArg odd}

  fails() {
    jq --argjson e "$1" '.notAffected = [$e]' ${config} >bad.json
    if ${bare} bad.json not-affected >out 2>err; then
      echo "advisory-watch took $1: $(cat out)"; exit 1
    fi
    grep -qF -- "$2" err || { echo "advisory-watch refused $1 with: $(cat err)"; exit 1; }
  }
  fails '{"package": "gizmo-1.98.1", "cves": ["CVE-2099-0001"], "reason": "r"}' '`gizmo-1.98.1` names version `1.98.1`'
  fails '{"package": "gizmo", "cves": ["CVE-2099-0001"], "reason": " "}' '`gizmo` gives no reason'
  fails '{"package": "gizmo", "cves": [], "reason": "r"}' '`gizmo` lists no CVEs'
  touch $out
''
