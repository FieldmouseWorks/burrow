# Producer restart re-adoption, judge pause vacating, and heavy-slotted judge
# builds, for real (burrow#1605):
#
# 1. Judge look pause vacating: a live autoland-judge-look-claude@ID unit stops
#    immediately when its repo is paused through `settings pause`, leaving zero
#    active look units and posting nothing; further requests while paused are
#    refused.
# 2. Judge producer restart mid-look: restarting autoland-judge.service leaves
#    the live look unit running with the same PID, re-opens its egress gate and
#    re-adopts it on startup; a re-delivered flow request joins the original
#    look and publishes one sealed comment and one signed conary/judgment check
#    run with zero duplicate looks.
# 3. Proof producer restart mid-run: restarting autoland-proof.service leaves
#    the live autoland-proof-work@ID unit running with the same PID without
#    cancelling its in-progress check run; a re-delivered flow request joins
#    the original worker and completes the original check run with a signed
#    verdict and zero duplicate runs.
# 4. Judge builds under heavy: autoland-judge-build@ID routes through
#    burrow-heavy slot admission, waiting while the single heavy slot is held
#    and running with HEAVY_SLOT=1 once released.
#
#   nix build .#checks.x86_64-linux.producer-restart -L
{ self, pkgs }:
let
  judgeState = "/var/lib/burrow/autoland-judge";
  proofState = "/var/lib/burrow/autoland-proof";
  git = "${pkgs.git}/bin/git";
  cn = pkgs.writeShellScriptBin "cn" "exit 0";

  # Stand-in judging engine: waits for a `release` file inside its look folder
  # so the test can pause or restart the producer mid-look deterministically.
  claude = pkgs.writeShellScriptBin "claude" ''
    model=
    dir=
    prev=
    for a in "$@"; do
      [ "$prev" = --model ] && model=$a
      [ "$prev" = --add-dir ] && dir=$a
      prev=$a
    done
    cat >/dev/null
    look_id=$(basename "$dir")
    while [ ! -e "$dir/release" ]; do
      sleep 0.1
    done
    printf '{"type":"result","subtype":"success","is_error":false,"session_id":"look-%s","structured_output":{"verdict":"pass","why":"Read it."},"modelUsage":{"%s":{}}}\n' "$look_id" "$model"
  '';

  fakeToken = pkgs.writeShellScript "fake-github-token" ''
    echo "test-installation-token"
  '';

  # Translates `gh api -i -X METHOD PATH [--input -]` to the local mock GitHub
  # server so both conary-github reads and burrow-github writes hit one state.
  fakeGh = pkgs.writeShellScriptBin "gh" ''
    if [ "$1" != "api" ]; then
      echo "fake gh only handles api, got: $*" >&2
      exit 2
    fi
    shift
    method="GET"
    path=""
    input_stdin=0
    headers=()
    while [ $# -gt 0 ]; do
      case "$1" in
        -i|--include) shift ;;
        -X|--method) method="$2"; shift 2 ;;
        -H|--header) headers+=(-H "$2"); shift 2 ;;
        --input)
          if [ "$2" = "-" ]; then input_stdin=1; fi
          shift 2
          ;;
        *)
          path="$1"
          shift
          ;;
      esac
    done
    path="''${path#/}"
    if [ "$input_stdin" -eq 1 ]; then
      exec ${pkgs.curl}/bin/curl -sS -g -i -X "$method" \
        -H "Content-Type: application/json" \
        "''${headers[@]}" \
        --data-binary @- \
        "http://127.0.0.1:8080/$path"
    else
      exec ${pkgs.curl}/bin/curl -sS -g -i -X "$method" \
        "''${headers[@]}" \
        "http://127.0.0.1:8080/$path"
    fi
  '';

  mockGitHub = pkgs.writeScript "mock-github.py" ''
    #!${pkgs.python3}/bin/python3
    import json
    import sys
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    from urllib.parse import parse_qs, urlparse

    meta = json.loads(open(sys.argv[1]).read())
    HEAD = meta["head"]
    BASE = meta["base"]
    TREE = meta["tree"]

    lock = threading.Lock()
    state = {
        "comments": [],
        "check_runs": [],
        "next_comment_id": 1,
        "next_run_id": 101,
    }

    BOT = {"login": "acme-workers[bot]", "id": 8, "type": "Bot"}
    PR_TITLE = "Add widget"
    PR_BODY = "Implements widget."

    def pr_payload():
        return {
            "number": 5,
            "state": "open",
            "title": PR_TITLE,
            "body": PR_BODY,
            "user": {"login": "sam", "id": 1, "type": "User"},
            "merged": False,
            "base": {
                "sha": BASE,
                "ref": "main",
                "repo": {"full_name": "acme/widget", "default_branch": "main"},
            },
            "head": {
                "sha": HEAD,
                "ref": "feature",
                "repo": {"full_name": "acme/widget", "default_branch": "main"},
            },
            "labels": [],
        }

    def snapshot_payload():
        return {
            "data": {
                "repository": {
                    "defaultBranchRef": {
                        "name": "main",
                        "target": {
                            "oid": BASE,
                            "statusCheckRollup": {"state": "SUCCESS"},
                        },
                    },
                    "pullRequest": {
                        "headRefOid": HEAD,
                        "baseRefName": "main",
                        "title": PR_TITLE,
                        "body": PR_BODY,
                        "isDraft": False,
                        "mergeStateStatus": "CLEAN",
                        "updatedAt": "2026-11-08T12:00:00Z",
                        "lastEditedAt": None,
                        "timelineItems": {"pageInfo": {"hasPreviousPage": False}, "nodes": []},
                        "retargets": {"nodes": []},
                        "renames": {"nodes": []},
                        "labels": {"pageInfo": {"hasNextPage": False}},
                        "reviewThreads": {"pageInfo": {"hasNextPage": False}, "nodes": []},
                        "reviews": {"totalCount": 0},
                        "comments": {"totalCount": len(state["comments"])},
                        "commits": {
                            "nodes": [
                                {
                                    "commit": {
                                        "oid": HEAD,
                                        "checkSuites": {"pageInfo": {"hasNextPage": False}, "nodes": []},
                                    }
                                }
                            ]
                        },
                    },
                }
            }
        }

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            pass

        def send_json(self, code, payload):
            raw = json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def read_json(self):
            n = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(n) if n > 0 else b"{}"
            return json.loads(raw.decode("utf-8"))

        def do_GET(self):
            parsed = urlparse(self.path)
            path = parsed.path
            qs = parse_qs(parsed.query)
            page = int(qs.get("page", ["1"])[0])
            with lock:
                if path == "/__state":
                    return self.send_json(200, state)
                if path == "/repos/acme/widget/pulls/5":
                    return self.send_json(200, pr_payload())
                if path == "/repos/acme/widget/pulls/5/reviews":
                    return self.send_json(200, [])
                if path == "/repos/acme/widget/issues/5/comments":
                    return self.send_json(200, state["comments"] if page == 1 else [])
                if path == f"/repos/acme/widget/commits/{HEAD}":
                    return self.send_json(200, {"sha": HEAD, "commit": {"tree": {"sha": TREE}}})
                if path == f"/repos/acme/widget/git/commits/{HEAD}":
                    return self.send_json(200, {"sha": HEAD, "tree": {"sha": TREE}})
                if path == f"/repos/acme/widget/commits/{HEAD}/check-runs":
                    want = qs.get("check_name", [None])[0]
                    runs = [
                        r for r in state["check_runs"]
                        if r["head_sha"] == HEAD and (want is None or r["name"] == want)
                    ]
                    if page > 1:
                        runs = []
                    return self.send_json(200, {"total_count": len(runs), "check_runs": runs})
            self.send_json(404, {"message": f"not found: {path}"})

        def do_POST(self):
            parsed = urlparse(self.path)
            path = parsed.path
            body = self.read_json()
            with lock:
                if path == "/graphql":
                    return self.send_json(200, snapshot_payload())
                if path == "/repos/acme/widget/issues/5/comments":
                    cid = state["next_comment_id"]
                    state["next_comment_id"] += 1
                    item = {"id": cid, "body": body.get("body", ""), "user": BOT}
                    state["comments"].append(item)
                    return self.send_json(201, item)
                if path == "/repos/acme/widget/check-runs":
                    rid = state["next_run_id"]
                    state["next_run_id"] += 1
                    run = {
                        "id": rid,
                        "name": body.get("name", ""),
                        "head_sha": body.get("head_sha", ""),
                        "status": body.get("status", "in_progress"),
                        "conclusion": body.get("conclusion"),
                        "external_id": body.get("external_id"),
                        "output": body.get("output"),
                    }
                    state["check_runs"].append(run)
                    return self.send_json(201, run)
            self.send_json(404, {"message": f"not found: {path}"})

        def do_PATCH(self):
            parsed = urlparse(self.path)
            path = parsed.path
            body = self.read_json()
            prefix = "/repos/acme/widget/check-runs/"
            if path.startswith(prefix):
                rid = int(path[len(prefix):])
                with lock:
                    for run in state["check_runs"]:
                        if run["id"] == rid:
                            for k in ("status", "conclusion", "output", "completed_at"):
                                if k in body:
                                    run[k] = body[k]
                            return self.send_json(200, run)
            self.send_json(404, {"message": f"not found: {path}"})

    ThreadingHTTPServer(("127.0.0.1", 8080), Handler).serve_forever()
  '';
in
pkgs.testers.runNixOSTest {
  name = "producer-restart";

  nodes.machine =
    { config, lib, ... }:
    let
      judgePkg = self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-judge;
      proofPkg = self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-proof;
      testJudgeConfig = pkgs.writeText "test-burrow-judge.json" (
        builtins.toJSON (
          config.burrow.autoland.plugins.judge.config
          // {
            api = "http://127.0.0.1:8080";
            github = "file:///srv/git";
            gh = "${fakeGh}/bin/gh";
            token = "${fakeToken}";
          }
        )
      );
      testProofConfig = pkgs.writeText "test-burrow-proof.json" (
        builtins.toJSON (
          config.burrow.autoland.plugins.proof.config
          // {
            github = "file:///srv/git";
            gh = "${fakeGh}/bin/gh";
          }
        )
      );
    in
    {
      imports = [
        (import ./pipeline-on.nix { })
        self.nixosModules.autoland
        self.nixosModules.agents
        self.nixosModules.cpu
        self.nixosModules.ledger
        self.nixosModules.github
      ];
      burrow.settings.allowed = [ "acme/widget" ];
      burrow.cpu = {
        enable = true;
        heavy.slots = 1;
      };
      burrow.ledger = {
        enable = true;
        package = cn;
        owners = [ "acme" ];
        anchorRepo = "acme/ledger";
        reviewers = [
          {
            login = "steward[bot]";
            id = 2;
          }
        ];
        controllerUser = "conary-flow";
      };
      burrow.events.enable = lib.mkForce false;
      burrow.github = {
        apps.workers = {
          id = 7;
          accountId = 8;
          slug = "acme-workers";
          keyFile = "/run/keys/workers.pem";
          api = "http://127.0.0.1:8080";
        };
        machinery = "workers";
      };
      burrow.claude.package = claude;
      burrow.autoland.plugins.proof = {
        enable = true;
        producer = "acme/proof";
        keyFile = "/run/keys/proof";
      };
      burrow.autoland.plugins.judge = {
        enable = true;
        producer = "acme/judge";
        keyFile = "/run/keys/judge";
        sealFile = "/run/keys/seal";
        claudeTokenFile = "/run/keys/claude-token";
      };
      # Override only the GitHub/git endpoints for the local mock server; all
      # systemd units, DynamicUser sandboxes, polkit rules, heavy slots, and
      # settings checks stay real.
      systemd.services.autoland-judge = {
        wantedBy = lib.mkForce [ ];
        serviceConfig.ExecStart = lib.mkForce "${judgePkg}/bin/burrow-judge producer ${testJudgeConfig}";
      };
      environment.etc."burrow/autoland-judge-plugin.json".source = lib.mkForce testJudgeConfig;
      systemd.services.autoland-proof = {
        wantedBy = lib.mkForce [ ];
        serviceConfig.ExecStart = lib.mkForce "${proofPkg}/bin/burrow-proof-plugin producer ${testProofConfig}";
      };
      environment.etc."burrow/autoland-proof-plugin.json".source = lib.mkForce testProofConfig;
      users.users.dev.isNormalUser = true;
      environment.systemPackages = [ pkgs.jq ];
    };

  testScript = ''
    import hashlib
    import json
    import shlex
    import time

    def mock_state():
        return json.loads(machine.succeed("${pkgs.curl}/bin/curl -sS http://127.0.0.1:8080/__state"))

    def active_units(pattern):
        out = machine.succeed(
            f"systemctl list-units --plain --no-legend --state=active,activating {shlex.quote(pattern)}"
        )
        return [line.split()[0] for line in out.splitlines() if line.strip()]

    def unit_pid(name):
        return machine.succeed(f"systemctl show -P MainPID {shlex.quote(name)}").strip()

    def unit_state(name):
        return machine.succeed(f"systemctl show -P ActiveState {shlex.quote(name)}").strip()

    def judge_as(cmd):
        return machine.succeed(f"runuser -u autoland-judge -- bash -c {shlex.quote('umask 0027; ' + cmd)}")

    machine.wait_for_unit("multi-user.target")

    # Prepare local bare git repo with base and head commits.
    meta = json.loads(machine.succeed("""
      set -e
      g="${git} -c user.name=t -c user.email=t@t"
      w=$(mktemp -d)
      cd "$w"
      $g init -q -b main
      echo base > f
      $g add f && $g commit -qm base
      base=$($g rev-parse HEAD)
      $g checkout -q -b feature
      echo changed > f
      $g add f && $g commit -qm head
      head=$($g rev-parse HEAD)
      tree=$($g rev-parse HEAD^{tree})
      mkdir -p /srv/git/acme
      $g clone -q --bare "$w" /srv/git/acme/widget.git
      $g -C /srv/git/acme/widget.git config uploadpack.allowAnySHA1InWant true
      chmod -R a+rX /srv/git
      printf '{"base":"%s","head":"%s","tree":"%s"}\n' "$base" "$head" "$tree"
    """))
    BASE = meta["base"]
    HEAD = meta["head"]
    TREE = meta["tree"]
    EMPTY_CTX = hashlib.sha256(b'{"version":2,"threads":[],"reviews":[]}').hexdigest()

    machine.succeed(f"printf %s {shlex.quote(json.dumps(meta))} >/run/mock-meta.json")
    machine.succeed("systemd-run --unit=mock-github ${mockGitHub} /run/mock-meta.json")
    machine.wait_for_open_port(8080)

    # Keys, flow config, and settings role routing.
    machine.succeed("install -d -m 0700 /run/keys")
    machine.succeed("head -c 32 /dev/urandom >/run/keys/proof")
    machine.succeed("head -c 32 /dev/urandom >/run/keys/judge")
    machine.succeed("printf %s abababababababababababababababababababababababababababababababab >/run/keys/seal")
    machine.succeed("printf 'sk-test-token\\n' >/run/keys/claude-token")
    machine.succeed("chmod 0400 /run/keys/*")

    flow_cfg = {
        "settings": {
            "verdict_authors": [{"login": "acme-workers[bot]", "id": 8}],
            "judge_key_file": "/run/autoland-flow-keys/judge-seal",
            "proofs": {
                "gate": {
                    "Run": [
                        "bash",
                        "-c",
                        "while [ ! -e /run/proof-release ]; do sleep 0.1; done; echo proof-ok",
                    ]
                }
            },
        }
    }
    machine.succeed("install -d -m 0755 /var/lib/burrow/flow-configs/acme")
    machine.succeed(
        f"printf %s {shlex.quote(json.dumps(flow_cfg))} >/var/lib/burrow/flow-configs/acme/widget.json && chmod 0644 /var/lib/burrow/flow-configs/acme/widget.json"
    )

    machine.succeed("runuser -u dev -- settings offer claude models a-model")
    machine.succeed("runuser -u dev -- settings offer claude efforts high")
    machine.succeed("runuser -u dev -- settings model judge claude a-model high")

    machine.succeed("systemctl start autoland-judge.service autoland-proof.service")
    machine.wait_for_file("/run/conary-producers/judge/producer.sock")
    machine.wait_for_file("/run/conary-producers/proof/producer.sock")

    judge_req = {
        "contract": "conary-plugin v5",
        "kind": "judge",
        "repo": "acme/widget",
        "pr": 5,
        "head": HEAD,
        "against": "Add widget\nImplements widget.",
        "author": {"engine": "claude", "session": "author-session"},
        "reviewers": [{"engine": "claude", "session": "reviewer-session"}],
        "why": ["r2"],
        "context": EMPTY_CTX,
        "execution": {
            "choice": {"engine": "claude", "model": "a-model", "effort": "high"},
            "context": {"kind": "fresh"},
        },
        "negotiated": {
            "by": {"engine": "claude", "session": None},
            "offers": {
                "models": [{"id": "a-model", "efforts": ["high"]}],
                "capabilities": {"sandbox": "brings", "network": False, "devices": [], "mcp": False},
                "meters": [],
            },
        },
    }
    machine.succeed(f"printf %s {shlex.quote(json.dumps(judge_req))} >/run/judge-req.json && chmod 0644 /run/judge-req.json")

    proof_req = {
        "contract": "conary-plugin v5",
        "kind": "proof",
        "repo": "acme/widget",
        "head": HEAD,
        "tree": TREE,
        "checks": ["gate"],
        "execution": {"choice": None, "context": {"kind": "fresh"}},
        "negotiated": {
            "by": {"engine": "burrow-proof", "session": None},
            "offers": {
                "models": [],
                "capabilities": {"sandbox": "brings", "network": True, "devices": [], "mcp": False},
                "meters": [],
            },
        },
    }
    machine.succeed(f"printf %s {shlex.quote(json.dumps(proof_req))} >/run/proof-req.json && chmod 0644 /run/proof-req.json")

    def spawn_plugin(unit_name, binary, req_path, out_path, err_path):
        script = f"exec {binary} plugin /etc/burrow/autoland-{unit_name.split('-')[1]}-plugin.json <{req_path} >{out_path} 2>{err_path}"
        machine.succeed(
            f"systemd-run --unit={unit_name} --uid=conary-flow --gid=conary-flow -- bash -c {shlex.quote(script)}"
        )

    def wait_for_unit_start(pattern, client_unit, err_path, service_unit, timeout=60):
        deadline = time.time() + timeout
        while time.time() < deadline:
            units = active_units(pattern)
            if units:
                return units
            if unit_state(f"{client_unit}.service") in ("failed", "inactive"):
                err = machine.execute(f"cat {err_path} 2>&1")[1]
                out = machine.execute(f"cat {err_path.replace('.err', '.out')} 2>&1")[1]
                log = machine.execute(f"journalctl -u {service_unit} -n 50 --no-pager 2>&1")[1]
                raise AssertionError(
                    f"{client_unit} exited before {pattern} started.\nstderr:\n{err}\nstdout:\n{out}\n{service_unit} journal:\n{log}"
                )
            time.sleep(0.2)
        log = machine.execute(f"journalctl -u {service_unit} -n 50 --no-pager 2>&1")[1]
        raise AssertionError(f"timed out waiting for {pattern}\n{service_unit} journal:\n{log}")

    with subtest("judge pause vacates live look units and refuses new requests"):
        spawn_plugin(
            "ask-judge-pause",
            "${self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-judge}/bin/burrow-judge",
            "/run/judge-req.json",
            "/tmp/judge-pause.out",
            "/tmp/judge-pause.err",
        )
        units = wait_for_unit_start(
            "autoland-judge-look-claude@*.service",
            "ask-judge-pause",
            "/tmp/judge-pause.err",
            "autoland-judge.service",
        )
        assert len(units) == 1, units

        machine.succeed("runuser -u dev -- settings pause acme/widget")
        machine.wait_until_succeeds(
            "test -z \"$(systemctl list-units --plain --no-legend --state=active,activating 'autoland-judge-look-*@.service')\"",
            timeout=30,
        )
        machine.wait_until_fails("systemctl is-active ask-judge-pause.service", timeout=30)

        # No verdict comment or check run went out for the vacated look.
        st = mock_state()
        assert st["comments"] == [], st
        assert st["check_runs"] == [], st

        # A new request while paused is refused without launching any look unit.
        machine.fail(
            "runuser -u conary-flow -- ${
              self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-judge
            }/bin/burrow-judge plugin /etc/burrow/autoland-judge-plugin.json </run/judge-req.json"
        )
        assert active_units("autoland-judge-look-*@.service") == []

        machine.succeed("runuser -u dev -- settings allow acme/widget")

    with subtest("restarting autoland-judge mid-look re-adopts it and joins redelivery with zero duplicates"):
        spawn_plugin(
            "ask-judge-1",
            "${self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-judge}/bin/burrow-judge",
            "/run/judge-req.json",
            "/tmp/judge-1.out",
            "/tmp/judge-1.err",
        )
        units_before = wait_for_unit_start(
            "autoland-judge-look-claude@*.service",
            "ask-judge-1",
            "/tmp/judge-1.err",
            "autoland-judge.service",
        )
        assert len(units_before) == 1, units_before
        look_unit = units_before[0]
        look_id = look_unit.split("@", 1)[1].removesuffix(".service")
        pid_before = unit_pid(look_unit)
        assert int(pid_before) > 0, pid_before

        # Restart the producer mid-look (as a deploy does).
        machine.succeed("systemctl restart autoland-judge.service")
        machine.wait_for_file("/run/conary-producers/judge/producer.sock")

        # Original look unit survived with the same PID and its egress gate was re-opened.
        assert unit_state(look_unit) == "activating", unit_state(look_unit)
        assert unit_pid(look_unit) == pid_before, (unit_pid(look_unit), pid_before)
        machine.wait_until_succeeds(f"test -S ${judgeState}/looks/{look_id}/gate.sock", timeout=15)
        # First client was drained cleanly without posting anything.
        machine.wait_until_fails("systemctl is-active ask-judge-1.service", timeout=30)
        st = mock_state()
        assert st["comments"] == [], st
        assert st["check_runs"] == [], st

        # Re-deliver the same flow request and let the surviving look finish.
        spawn_plugin(
            "ask-judge-2",
            "${self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-judge}/bin/burrow-judge",
            "/run/judge-req.json",
            "/tmp/judge-2.out",
            "/tmp/judge-2.err",
        )
        # Allow the re-delivered request to attach, then release the original look.
        time.sleep(1.0)
        assert active_units("autoland-judge-look-claude@*.service") == [look_unit]
        judge_as(f"touch ${judgeState}/looks/{look_id}/release")

        machine.wait_until_fails("systemctl is-active ask-judge-2.service", timeout=60)
        assert machine.succeed("systemctl show -P Result ask-judge-2.service").strip() == "success", (
            machine.succeed("cat /tmp/judge-2.err"),
            machine.succeed("journalctl -u autoland-judge.service -n 50 --no-pager"),
        )
        resp = json.loads(machine.succeed("cat /tmp/judge-2.out"))
        assert resp["kind"] == "judge" and resp["verdict"] == "pass", resp
        assert resp["by"]["session"] == f"look-{look_id}", resp

        # Exactly one sealed comment and one signed conary/judgment check run, zero duplicate looks.
        st = mock_state()
        assert len(st["comments"]) == 1, st
        assert "autoland-judgment:" in st["comments"][0]["body"], st["comments"][0]
        judgment_runs = [r for r in st["check_runs"] if r["name"] == "conary/judgment"]
        assert len(judgment_runs) == 1, judgment_runs
        assert judgment_runs[0]["status"] == "completed", judgment_runs[0]
        assert judgment_runs[0]["conclusion"] == "success", judgment_runs[0]
        assert "conary service v1" in (judgment_runs[0]["output"] or {}).get("text", ""), judgment_runs[0]
        assert active_units("autoland-judge-look-claude@*.service") == []

    with subtest("restarting autoland-proof mid-run re-adopts it and joins redelivery with zero duplicates"):
        spawn_plugin(
            "ask-proof-1",
            "${self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-proof}/bin/burrow-proof-plugin",
            "/run/proof-req.json",
            "/tmp/proof-1.out",
            "/tmp/proof-1.err",
        )
        units_before = wait_for_unit_start(
            "autoland-proof-work@*.service",
            "ask-proof-1",
            "/tmp/proof-1.err",
            "autoland-proof.service",
        )
        assert len(units_before) == 1, units_before
        work_unit = units_before[0]
        pid_before = unit_pid(work_unit)
        assert int(pid_before) > 0, pid_before

        st = mock_state()
        gate_runs = [r for r in st["check_runs"] if r["name"] == "gate"]
        assert len(gate_runs) == 1 and gate_runs[0]["status"] == "in_progress", gate_runs
        orig_run_id = gate_runs[0]["id"]

        # Restart the proof producer mid-run.
        machine.succeed("systemctl restart autoland-proof.service")
        machine.wait_for_file("/run/conary-producers/proof/producer.sock")

        # Worker unit survived with the same PID and check run was NOT cancelled.
        assert unit_state(work_unit) == "activating", unit_state(work_unit)
        assert unit_pid(work_unit) == pid_before, (unit_pid(work_unit), pid_before)
        machine.wait_until_fails("systemctl is-active ask-proof-1.service", timeout=30)
        st = mock_state()
        gate_runs = [r for r in st["check_runs"] if r["name"] == "gate"]
        assert len(gate_runs) == 1 and gate_runs[0]["status"] == "in_progress", gate_runs

        # Re-deliver the same proof request and release the surviving worker.
        spawn_plugin(
            "ask-proof-2",
            "${self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-proof}/bin/burrow-proof-plugin",
            "/run/proof-req.json",
            "/tmp/proof-2.out",
            "/tmp/proof-2.err",
        )
        time.sleep(1.0)
        assert active_units("autoland-proof-work@*.service") == [work_unit]
        machine.succeed("touch /run/proof-release && chmod 0644 /run/proof-release")

        machine.wait_until_fails("systemctl is-active ask-proof-2.service", timeout=60)
        assert machine.succeed("systemctl show -P Result ask-proof-2.service").strip() == "success", (
            machine.succeed("cat /tmp/proof-2.err"),
            machine.succeed("journalctl -u autoland-proof.service -n 50 --no-pager"),
        )
        resp = json.loads(machine.succeed("cat /tmp/proof-2.out"))
        assert resp["kind"] == "proof", resp
        assert len(resp["results"]) == 1 and resp["results"][0]["verdict"] == "pass", resp

        # Still the exact same single check run, now signed and passed.
        st = mock_state()
        gate_runs = [r for r in st["check_runs"] if r["name"] == "gate"]
        assert len(gate_runs) == 1, gate_runs
        assert gate_runs[0]["id"] == orig_run_id, gate_runs
        assert gate_runs[0]["status"] == "completed", gate_runs[0]
        assert gate_runs[0]["conclusion"] == "success", gate_runs[0]
        assert "conary service v1" in (gate_runs[0]["output"] or {}).get("text", ""), gate_runs[0]
        assert active_units("autoland-proof-work@*.service") == []

    with subtest("autoland-judge-build@ routes through burrow-heavy slot admission"):
        run_dir = "${judgeState}/runs/b1"
        spec = {
            "mode": "proof",
            "repo": "acme/widget",
            "head": HEAD,
            "tree": TREE,
            "check": "gate",
            "recipe": {"Run": ["bash", "-c", "echo HEAVY_SLOT=$HEAVY_SLOT"]},
        }
        judge_as(" && ".join([
            f"mkdir -m 0750 -p {run_dir}",
            f"${git} -c safe.directory=/srv/git/acme/widget.git clone -q --mirror /srv/git/acme/widget.git {run_dir}/repo.git",
            f": >{run_dir}/log && chmod 0660 {run_dir}/log",
            f"printf %s {shlex.quote(json.dumps(spec))} >{run_dir}/spec.json",
        ]))
        # Hold the single heavy slot.
        machine.succeed("systemd-run --unit=hold-heavy heavy -- ${pkgs.coreutils}/bin/sleep 60")
        machine.wait_until_succeeds("heavy status | grep -q 'busy'", timeout=15)

        # Start judge build non-blocking: it must wait for the heavy slot.
        machine.succeed("runuser -u autoland-judge -- systemctl start --no-block autoland-judge-build@b1.service")
        time.sleep(1.5)
        assert unit_state("autoland-judge-build@b1.service") == "activating", (
            unit_state("autoland-judge-build@b1.service"),
            judge_as(f"cat {run_dir}/log"),
        )
        assert "HEAVY_SLOT=" not in judge_as(f"cat {run_dir}/log")

        # Release the heavy slot: the build acquires slot 1 and succeeds.
        machine.succeed("systemctl stop hold-heavy.service")
        machine.wait_until_succeeds(
            "test \"$(systemctl show -P ActiveState autoland-judge-build@b1.service)\" = active",
            timeout=30,
        )
        assert machine.succeed("systemctl show -P ExecMainStatus autoland-judge-build@b1.service").strip() == "0"
        log = judge_as(f"cat {run_dir}/log")
        assert "HEAVY_SLOT=1" in log, log
        judge_as("systemctl stop autoland-judge-build@b1.service")
  '';
}
