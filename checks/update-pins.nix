# burrow.updates.pins: option rendering into update.json, module assertions
# refusing invalid pin paths and flake output attributes, and an end-to-end
# bump run with real burrow-update + real `cn class` against rendered
# CONARY_POLICY (proving a non-pin bump classifies R1 and a bump moving a
# pinned surface regenerates the pin onto the bump PR and classifies R2).
{ self, pkgs, nixpkgs, system, ... }:
let
  inherit (nixpkgs) lib;
  example = self.nixosConfigurations.example;
  machine = extra: (example.extendModules { modules = [ extra ]; }).config;

  configured = machine {
    burrow.updates.pins = {
      "tests/secrets.json" = "legacyPackages.${system}.pins.secrets";
      "pins/egress.json" = "pins.egress";
    };
  };

  policyMachine = machine ({ config, ... }: {
    burrow.ledger.package = lib.mkForce (
      self.packages.${system}.conary.override {
        git = config.programs.git.package;
      }
    );
    burrow.ledger.policy.repos."sam/homelab" = {
      r2 = [ "^tests/secrets\\.json$" ];
      live = true;
    };
  });
  policy = policyMachine.burrow.ledger.env.CONARY_POLICY;

  pinAssertions = extra: let
    m = example.extendModules { modules = [ extra ]; };
    defs = lib.filter (d: lib.hasSuffix "/modules/updates/pins.nix" (toString d.file))
      m.options.assertions.definitionsWithLocations;
  in lib.concatMap (d: d.value) defs;
  failedMsgs = extra: map (a: a.message) (lib.filter (a: !a.assertion) (pinAssertions extra));

  validFails = failedMsgs {
    burrow.updates.pins = {
      "tests/secrets.json" = "legacyPackages.${system}.pins.secrets";
      "out.json" = "pins.multi^out";
    };
  };

  badPaths = [
    "" "/abs.json" "tests/" "tests//a.json" "." "./a.json" "a/./b.json"
    ".." "../a.json" "a/../b.json" ".git" ".git/config" "sub/.git/config"
    "flake.lock" "tests/\n.json"
  ];
  badOutputs = [
    "" "-option" "pins.a b" "pins.a\tb" "pins.a\nb" "pins.a#frag"
    (builtins.fromJSON "\"pins.\\u001ba\"")
  ];

  unrejectedPaths = lib.filter (p:
    !(lib.any (lib.hasInfix "invalid pin path") (failedMsgs { burrow.updates.pins.${p} = "pins.secrets"; }))
  ) badPaths;
  unrejectedManifest = lib.any (m: !(lib.hasInfix "invalid pin path" m)) (failedMsgs {
    burrow.updates.claudeManifest = "claude-code.json";
    burrow.claude.manifest = "claude-code.json";
    burrow.updates.pins."claude-code.json" = "pins.claude";
  }) || failedMsgs {
    burrow.updates.claudeManifest = "claude-code.json";
    burrow.claude.manifest = "claude-code.json";
    burrow.updates.pins."claude-code.json" = "pins.claude";
  } == [ ];
  unrejectedOutputs = lib.filter (o:
    !(lib.any (lib.hasInfix "invalid flake output attribute") (failedMsgs { burrow.updates.pins."tests/secrets.json" = o; }))
  ) badOutputs;

  evalErrors =
    lib.optional (validFails != [ ]) "valid pins assertions failed: ${toString validFails}"
    ++ lib.optional (example.config.burrow.updates.pins != { }) "default burrow.updates.pins is not { }"
    ++ lib.optional (unrejectedPaths != [ ]) "invalid pin paths were accepted: ${builtins.toJSON unrejectedPaths}"
    ++ lib.optional unrejectedManifest "pin path matching claudeManifest was accepted"
    ++ lib.optional (unrejectedOutputs != [ ]) "invalid pin outputs were accepted: ${builtins.toJSON unrejectedOutputs}"
    ++ lib.optional (policyMachine.burrow.ledger.policy.repos."sam/homelab".r2 != [ "^tests/secrets\\.json$" ]
      || policyMachine.burrow.ledger.policy.repos."sam/homelab".live != true)
      "rendered repo policy did not preserve r2/live settings";

  driver = pkgs.writers.writePython3Bin "update-pins-driver" {
    flakeIgnore = [ "E501" ];
  } ''
    import http.server
    import json
    import os
    import pathlib
    import subprocess
    import sys
    import tempfile
    import textwrap
    import threading

    burrow_update = sys.argv[1]
    cn = sys.argv[2]
    policy_path = sys.argv[3]
    git_bin = sys.argv[4]
    curl_bin = sys.argv[5]
    install_bin = sys.argv[6]


    def exe(path, content):
        p = pathlib.Path(path)
        p.write_text(content)
        p.chmod(0o755)


    def git(cwd, *args):
        return subprocess.check_output([git_bin, "-C", str(cwd), *args], text=True).strip()


    def lock_text(nixpkgs_rev, burrow_rev):
        return (
            '{"nodes": {\n'
            '"root": {"inputs": {"nixpkgs": "nixpkgs", "burrow": "burrow"}},\n'
            f'"nixpkgs": {{"locked": {{"rev": "{nixpkgs_rev}"}}}},\n'
            f'"burrow": {{"locked": {{"rev": "{burrow_rev}"}}}}\n'
            '}}\n'
        )


    with tempfile.TemporaryDirectory() as td:
        root = pathlib.Path(td)
        home = root / "home"
        home.mkdir()
        (home / ".gitconfig").write_text(
            "[user]\n\tname = test\n\temail = test@example.org\n"
            "[init]\n\tdefaultBranch = main\n[advice]\n\tdetachedHead = false\n"
        )
        eval_state = root / "eval-state"
        eval_state.mkdir(mode=0o700)
        os.environ["BURROW_EVAL_STATE_DIR"] = str(eval_state)
        os.environ["HOME"] = str(home)
        os.environ["GIT_CONFIG_NOSYSTEM"] = "1"

        bin_dir = root / "bin"
        bin_dir.mkdir()
        tools_dir = root / "tools"
        tools_dir.mkdir()
        state_dir = root / "state"
        (state_dir / "logs").mkdir(parents=True)
        (state_dir / "jobs").mkdir(parents=True)
        switch_dir = root / "switch"
        switch_dir.mkdir()
        current_sys = root / "current-system"
        (current_sys / "sw/bin").mkdir(parents=True)
        store_dir = root / "store"
        store_dir.mkdir()

        exe(tools_dir / "sudo", "#!/bin/sh\n[ \"$1\" = -- ] || exit 9\nshift\nexec \"$@\"\n")
        exe(tools_dir / "runuser", "#!/bin/sh\nshift 3\nexec \"$@\"\n")
        exe(tools_dir / "install", textwrap.dedent(f"""\
            #!{sys.executable}
            import os
            import sys
            args = []
            it = iter(sys.argv[1:])
            for a in it:
                if a in ("-o", "-g"):
                    next(it, None)
                else:
                    args.append(a)
            os.execv("{install_bin}", ["install", *args])
        """))
        for t in ("switch", "confirm", "health", "notify", "vulnix", "curl", "logger", "systemctl"):
            exe(tools_dir / t, "#!/bin/sh\nexit 0\n")

        exe(current_sys / "sw/bin/nixos-version", (
            "#!/bin/sh\n"
            "[ \"$1\" = --configuration-revision ] || exit 9\n"
            f"cat {current_sys}/revision\n"
        ))

        exe(bin_dir / "proj", "#!/bin/sh\necho homelab-1\n")
        exe(bin_dir / "gh", textwrap.dedent(f"""\
            #!/bin/sh
            url=$(cat "$HOME/api_url")
            [ "$1" = api ] && [ "$2" = -i ] || exit 9
            shift 2
            method=GET path= input=
            while [ $# -gt 0 ]; do
              case "$1" in
                -X) method=$2; shift 2 ;;
                -H) shift 2 ;;
                --input) input=$2; shift 2 ;;
                *) path=$1; shift ;;
              esac
            done
            if [ "$input" = "-" ]; then
              exec {curl_bin} -sS -i -X "$method" -H "Content-Type: application/json" --data-binary @- "$url/$path"
            else
              exec {curl_bin} -sS -i -X "$method" "$url/$path"
            fi
        """))
        exe(bin_dir / "nix", textwrap.dedent(f"""\
            #!/bin/sh
            set -eu
            pin_val() {{
              rev=$({git_bin} -C "$1" show "$2:flake.lock" | sed -n 's|^"burrow": {{"locked": {{"rev": "\\([0-9a-f]*\\)"}}.*|\\1|p')
              printf '{{"burrow":"%s"}}\\n' "$rev"
            }}
            case "''${{1:-}} ''${{2:-}}" in
              "flake metadata")
                printf '{{"locks": '; cat "$4/flake.lock"; echo '}}'
                exit 0 ;;
              "flake update")
                [ -e "$HOME/upstream-$3" ] || exit 0
                rev=$(cat "$HOME/upstream-$3")
                sed -i "s|^\\"$3\\": {{\\"locked\\": {{\\"rev\\": \\"[0-9a-f]*\\"}}}}|\\"$3\\": {{\\"locked\\": {{\\"rev\\": \\"$rev\\"}}}}|" "$5/flake.lock"
                exit 0 ;;
              "eval --raw")
                ref=$(printf '%s\\n' "$3" | sed -n 's|^git+file://\\([^?]*\\)?rev=\\([0-9a-f]*\\)#checks\\.[^.]*\\.\\(.*\\)\\.drvPath$|\\1 \\2 \\3|p')
                set -- $ref
                drv="{store_dir}/$(printf '%s\\n' "$3" "$({git_bin} -C "$1" ls-tree -r "$2" -- flake.lock tests/secrets.json)" | sha256sum | cut -c1-32)-vm-test-$3.drv"
                mkdir -p "$HOME/drvs"
                echo "$1 $2 $3" >"$HOME/drvs/''${{drv##*/}}"
                touch "$drv"
                printf '%s' "$drv"
                exit 0 ;;
            esac
            case "$*" in
              *'.drv^*'*)
                drv=$(printf '%s\\n' "$*" | sed -n 's|.* \\([^ ]*\\.drv\\)\\^\\*$|\\1|p')
                read -r dir commit name <"$HOME/drvs/''${{drv##*/}}"
                want=$(pin_val "$dir" "$commit")
                got=$({git_bin} -C "$dir" show "$commit:tests/secrets.json" 2>/dev/null || true)
                [ "$got" = "$want" ] || {{ echo "pin drift: got '$got', want '$want'" >&2; exit 1; }}
                exit 0 ;;
              *" --json "*)
                link= targets=
                shift
                while [ $# -gt 0 ]; do
                  case $1 in
                    --out-link) link=$2; shift ;;
                    git+file://*) targets="$targets $1" ;;
                  esac
                  shift
                done
                printf '['
                sep= idx=0
                for t in $targets; do
                  d=$(printf '%s\\n' "$t" | sed -n 's|^git+file://\\([^?]*\\)?rev=.*|\\1|p')
                  c=$(printf '%s\\n' "$t" | sed -n 's|^.*?rev=\\([0-9a-f]*\\)#.*|\\1|p')
                  out="{store_dir}/pin-$idx-$(printf '%s' "$c" | cut -c1-12)"
                  pin_val "$d" "$c" >"$out"
                  [ -z "$link" ] || ln -sfn "$out" "$link"
                  printf '%s{{"drvPath":"/nix/store/pin-%s.drv","outputs":{{"out":"%s"}}}}' "$sep" "$idx" "$out"
                  sep=,
                  idx=$((idx + 1))
                done
                echo ']'
                exit 0 ;;
            esac
            link= expr= ref=
            while [ $# -gt 0 ]; do
              case $1 in
                --expr) expr=$2; shift ;;
                --out-link) link=$2; shift ;;
                *'#nixosConfigurations.'*) ref=$1 ;;
              esac
              shift
            done
            if [ -n "$expr" ]; then
              dir=$(printf '%s\\n' "$expr" | sed -n 's|.*git+file://\\([^?]*\\)?rev=.*|\\1|p')
              commit=$(printf '%s\\n' "$expr" | sed -n 's|.*?rev=\\([0-9a-f]*\\).*|\\1|p')
              stamp=$(printf '%s\\n' "$expr" | sed -n 's|.*mkForce \\([^;]*\\);.*|\\1|p')
            else
              dir=''${{ref%%#*}}
              commit=$({git_bin} -C "$dir" rev-parse HEAD)
              stamp="\\"$commit\\""
            fi
            sys="{store_dir}/$(printf '%s\\n' "$({git_bin} -C "$dir" ls-tree -r "$commit" -- flake.lock tests/secrets.json)" "$stamp" | sha256sum | cut -c1-32)-nixos-system"
            if [ ! -d "$sys" ]; then
              mkdir -p "$sys/sw/bin"
              rev=$(printf '%s' "$stamp" | tr -d '"')
              [ "$rev" != null ] || rev=
              printf '%s\\n' "$rev" >"$sys/revision"
              ln -s "{current_sys}/sw/bin/nixos-version" "$sys/sw/bin/nixos-version"
            fi
            [ -z "$link" ] || ln -sfn "$sys" "$link"
            echo "$sys"
        """))

        origin = root / "origin.git"
        subprocess.check_call([git_bin, "init", "-q", "--bare", "-b", "main", str(origin)])
        seed = root / "seed"
        subprocess.check_call([git_bin, "clone", "-q", str(origin), str(seed)])
        a40 = "a" * 40
        b40 = "b" * 40
        c40 = "c" * 40
        d40 = "d" * 40
        (seed / "flake.lock").write_text(lock_text(a40, b40))
        (seed / "tests").mkdir()
        (seed / "tests/secrets.json").write_text(json.dumps({"burrow": b40}, separators=(",", ":")) + "\n")
        subprocess.check_call([git_bin, "-C", str(seed), "add", "flake.lock", "tests/secrets.json"])
        subprocess.check_call([git_bin, "-C", str(seed), "commit", "-qm", "init"])
        subprocess.check_call([git_bin, "-C", str(seed), "push", "-q", "origin", "HEAD:main"])
        main_sha = git(seed, "rev-parse", "HEAD")
        (current_sys / "revision").write_text(main_sha + "\n")

        prs = {}
        open_pr = [None]
        next_pr = [1]
        git_refs = {}
        git_commits = {}
        made = [0]

        def pull_obj(pr):
            repo_obj = {"full_name": "sam/homelab", "default_branch": "main"}
            return {
                "number": pr["number"],
                "state": "open",
                "title": pr["title"],
                "body": pr["body"],
                "user": {"login": "sam", "id": 1, "type": "User"},
                "merged": False,
                "created_at": "2026-11-28T09:00:00Z",
                "updated_at": "2026-11-28T10:00:00Z",
                "merged_at": None,
                "merge_commit_sha": None,
                "auto_merge": None,
                "base": {"sha": pr["base"], "ref": "main", "repo": repo_obj},
                "head": {"sha": pr["head"], "ref": "box-update", "repo": repo_obj},
                "labels": [],
            }

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def send_json(self, code, data):
                raw = json.dumps(data).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def handle_req(self, method):
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length else b""
                body = json.loads(raw) if raw else None
                path = self.path.split("?", 1)[0]
                if not path.startswith("/repos/"):
                    return self.send_json(404, {"message": "not found"})
                parts = path[len("/repos/"):].split("/", 2)
                repo = f"{parts[0]}/{parts[1]}"
                rest = parts[2]
                if method == "GET" and rest == "pulls":
                    if open_pr[0] is None:
                        return self.send_json(200, [])
                    return self.send_json(200, [pull_obj(prs[open_pr[0]])])
                if method == "POST" and rest == "pulls":
                    n = next_pr[0]
                    next_pr[0] += 1
                    open_pr[0] = n
                    base_sha = git(origin, "rev-parse", f"refs/heads/{body['base']}")
                    head_sha = git(origin, "rev-parse", f"refs/heads/{body['head']}")
                    diff_out = git(origin, "diff", "--name-status", f"{base_sha}..{head_sha}")
                    files = []
                    for line in diff_out.splitlines():
                        st, fn = line.split("\t", 1)
                        files.append({
                            "filename": fn,
                            "status": {"A": "added", "M": "modified", "D": "removed"}.get(st, "modified"),
                        })
                    prs[n] = {
                        "number": n,
                        "base": base_sha,
                        "head": head_sha,
                        "title": body["title"],
                        "body": body["body"],
                        "files": files,
                    }
                    return self.send_json(201, {
                        "number": n,
                        "html_url": f"https://github.com/sam/homelab/pull/{n}",
                    })
                if method == "POST" and rest.startswith("issues/") and rest.endswith("/labels"):
                    return self.send_json(200, [])
                if method == "GET" and rest.startswith("pulls/"):
                    sub = rest[len("pulls/"):].split("/")
                    n = int(sub[0])
                    if len(sub) == 1:
                        return self.send_json(200, pull_obj(prs[n]))
                    if sub[1] == "files":
                        return self.send_json(200, prs[n]["files"])
                    if sub[1] == "reviews":
                        return self.send_json(200, [])
                if method == "GET" and rest.startswith("issues/"):
                    return self.send_json(200, [])
                if method == "GET" and rest.endswith("/check-runs"):
                    return self.send_json(200, {"total_count": 0, "check_runs": []})
                if method == "GET" and rest.endswith("/statuses"):
                    return self.send_json(200, [])
                if method == "GET" and rest.startswith("compare/"):
                    head_sha = rest[len("compare/"):].split("...")[-1]
                    pr = next(p for p in prs.values() if p["head"] == head_sha)
                    return self.send_json(200, {
                        "merge_base_commit": {"sha": pr["base"]},
                        "files": pr["files"],
                    })
                if method == "GET" and rest.startswith("git/ref/"):
                    name = "refs/" + rest[len("git/ref/"):]
                    sha = git_refs.get((repo, name))
                    return self.send_json(200, {"ref": name, "object": {"sha": sha}}) if sha else self.send_json(404, {"message": "Not Found"})
                if method == "GET" and rest.startswith("git/commits/"):
                    c = git_commits.get(rest[len("git/commits/"):])
                    return self.send_json(200, c) if c else self.send_json(404, {"message": "Not Found"})
                if method == "POST" and rest in ("git/blobs", "git/trees"):
                    made[0] += 1
                    return self.send_json(201, {"sha": f"{made[0]:040x}"})
                if method == "POST" and rest == "git/commits":
                    made[0] += 1
                    sha = f"{made[0]:040x}"
                    git_commits[sha] = {
                        "sha": sha,
                        "message": body["message"],
                        "parents": [{"sha": p} for p in body["parents"]],
                        "tree": {"sha": body["tree"]},
                    }
                    return self.send_json(201, {"sha": sha})
                if method == "POST" and rest == "git/refs":
                    git_refs[(repo, body["ref"])] = body["sha"]
                    return self.send_json(201, {"ref": body["ref"], "object": {"sha": body["sha"]}})
                if method == "PATCH" and rest.startswith("git/refs/"):
                    name = "refs/" + rest[len("git/refs/"):]
                    git_refs[(repo, name)] = body["sha"]
                    return self.send_json(200, {"ref": name, "object": {"sha": body["sha"]}})
                return self.send_json(404, {"message": f"unhandled {method} {path}"})

            def do_GET(self):
                self.handle_req("GET")

            def do_POST(self):
                self.handle_req("POST")

            def do_PATCH(self):
                self.handle_req("PATCH")

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        api_url = f"http://127.0.0.1:{port}"
        (home / "api_url").write_text(api_url)

        cfg_path = root / "update.json"
        cfg_path.write_text(json.dumps({
            "update": "box-update",
            "host": "box",
            "state": str(state_dir),
            "work": str(root / "work"),
            "user": "sam",
            "home": str(home),
            "uid": os.getuid(),
            "runuser": str(tools_dir / "runuser"),
            "path": f"{bin_dir}:{os.environ['PATH']}",
            "configuration": "box",
            "system": "x86_64-linux",
            "heavy": None,
            "program": burrow_update,
            "project": "homelab",
            "app": None,
            "train": {
                "repo": "sam/homelab",
                "branch": "box-update",
                "settled": "review-settled",
                "context": "conary/train",
                "steward": "sams-steward",
                "first": "first",
            },
            "covers": None,
            "origin": str(origin),
            "flake": str(root / "operator"),
            "group": "users",
            "owner": "Sam",
            "manifest": None,
            "releases": "https://downloads.example/claude",
            "checks": ["pins"],
            "pins": {"tests/secrets.json": "pins.secrets"},
            "within": "15min",
            "switchState": str(switch_dir),
            "currentSystem": str(current_sys),
            "lock": str(root / "update.lock"),
            "wake": str(state_dir / "update-wake.json"),
            "timers": ["burrow-events-catch-up.timer"],
            "tools": {
                "sudo": str(tools_dir / "sudo"),
                "switch": str(tools_dir / "switch"),
                "confirm": str(tools_dir / "confirm"),
                "boot": None,
                "health": str(tools_dir / "health"),
                "notify": str(tools_dir / "notify"),
                "vulnix": str(tools_dir / "vulnix"),
                "curl": str(tools_dir / "curl"),
                "install": str(tools_dir / "install"),
                "logger": str(tools_dir / "logger"),
                "systemctl": str(tools_dir / "systemctl"),
            },
        }))

        cn_env = {
            "PATH": os.environ["PATH"],
            "HOME": str(home),
            "CONARY_LEDGER": str(root / "ledger"),
            "CONARY_ANCHOR_REPO": "sam/homelab",
            "CONARY_REVIEWERS": "sams-steward[bot]:123457",
            "CONARY_OWN_CONTEXTS": "review-settled",
            "CONARY_POLICY": policy_path,
            "GITHUB_API_URL": api_url,
            "GH_TOKEN": "test-token",
        }
        subprocess.check_call([cn, "init"], env=cn_env)

        # Scenario 1: non-pinned input (nixpkgs) bumps -> only flake.lock moves -> R1.
        (home / "upstream-nixpkgs").write_text(c40)
        subprocess.check_call([burrow_update, str(cfg_path)])
        pr1 = prs[1]
        assert [f["filename"] for f in pr1["files"]] == ["flake.lock"], pr1
        assert "Regenerated pins:" not in pr1["body"], pr1["body"]
        cls1 = json.loads(subprocess.check_output(
            [cn, "class", "--head", pr1["head"], "sam/homelab", "1"], env=cn_env, text=True
        ))
        assert cls1["class"] == "R1" and cls1["because"] is None, cls1

        # Land PR #1 on main before Scenario 2.
        subprocess.check_call([git_bin, "-C", str(origin), "update-ref", "refs/heads/main", pr1["head"]])
        (current_sys / "revision").write_text(pr1["head"] + "\n")
        open_pr[0] = None

        # Scenario 2: pinned input (burrow) bumps -> regenerates tests/secrets.json -> R2.
        (home / "upstream-burrow").write_text(d40)
        subprocess.check_call([burrow_update, str(cfg_path)])
        pr2 = prs[2]
        assert sorted(f["filename"] for f in pr2["files"]) == ["flake.lock", "tests/secrets.json"], pr2
        assert "Regenerated pins: tests/secrets.json." in pr2["body"], pr2["body"]
        cls2 = json.loads(subprocess.check_output(
            [cn, "class", "--head", pr2["head"], "sam/homelab", "2"], env=cn_env, text=True
        ))
        assert cls2["class"] == "R2" and cls2["because"] == "tests/secrets.json", cls2
        print("update-pins check passed: PR #1 -> R1, PR #2 -> R2 (tests/secrets.json)")
  '';
in
pkgs.runCommand "update-pins-check" {
  nativeBuildInputs = [ pkgs.jq pkgs.git pkgs.coreutils ];
} ''
  ${lib.concatMapStrings (e: "echo ${lib.escapeShellArg e}\n") evalErrors}
  [ ${toString (builtins.length evalErrors)} = 0 ]

  defaultCfg=$(grep -aoE '/nix/store/[a-z0-9]+-update\.json' ${example.config.burrow.tools.update}/bin/${example.config.burrow.prefix}-update | head -1)
  pinnedCfg=$(grep -aoE '/nix/store/[a-z0-9]+-update\.json' ${configured.burrow.tools.update}/bin/${configured.burrow.prefix}-update | head -1)
  jq -e '.pins == {}' "$defaultCfg" >/dev/null || { echo "default pins not empty"; exit 1; }
  jq -e --arg s ${lib.escapeShellArg "legacyPackages.${system}.pins.secrets"} \
    '.pins == {"tests/secrets.json": $s, "pins/egress.json": "pins.egress"}' "$pinnedCfg" >/dev/null \
    || { echo "configured pins mismatch: $(jq -c .pins "$pinnedCfg")"; exit 1; }

  ${driver}/bin/update-pins-driver \
    ${self.packages.${system}.burrow-update}/bin/burrow-update \
    ${self.packages.${system}.conary}/bin/cn \
    ${policy} \
    ${pkgs.git}/bin/git \
    ${pkgs.curl}/bin/curl \
    ${pkgs.coreutils}/bin/install
  touch $out
''
