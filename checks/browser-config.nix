# Fast non-VM check for burrow.browser's nftables guard (input/output/forward
# + ct original proto-dst + destroy table), browser-guard health check, and
# isolated CDP-pipe selftest protocol.
{ self, pkgs, ... }:
let
  inherit (pkgs) lib;
  cfg = self.nixosConfigurations.example.config;
  nftCfg =
    (self.nixosConfigurations.example.extendModules {
      modules = [ { networking.nftables.enable = true; } ];
    }).config;
  table = nftCfg.networking.nftables.tables.burrow-browser.content;
  guardCheck = cfg.burrow.health.checks.browser-guard;

  nftGuardCheck = nftCfg.burrow.health.checks.browser-guard;
  fakeNft = pkgs.writeShellScriptBin "nft" ''
    cat "$FAKE_NFT_TABLE"
  '';
  # Run browser-guard against a stand-in nft so we can prove it fails when
  # ct original proto-dst rules are stripped or the UID is wrong (10010 vs 1001).
  guardProbe = pkgs.writeShellScript "probe-browser-guard" ''
    export PATH=${lib.makeBinPath [ pkgs.coreutils ]}
    ${lib.replaceStrings [ "${pkgs.nftables}/bin/nft" ] [ "${fakeNft}/bin/nft" ] nftGuardCheck}
  '';
  uidCollideCfg =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          networking.nftables.enable = true;
          users.users.dev.uid = lib.mkForce 6080;
        }
      ];
    }).config;
  uidCollideProbe = pkgs.writeShellScript "probe-browser-guard-uid-collide" ''
    export PATH=${lib.makeBinPath [ pkgs.coreutils ]}
    ${lib.replaceStrings [ "${pkgs.nftables}/bin/nft" ] [ "${fakeNft}/bin/nft" ]
      uidCollideCfg.burrow.health.checks.browser-guard
    }
  '';
  # `burrow-browser selftest` verifies 2 rAFs, trusted click, Browser.close,
  # and surfaces failures cleanly without needing Chromium in the sandbox.
  fakeChrome = pkgs.writeScript "fake-chrome" ''
    #!${pkgs.python3}/bin/python3
    import json, os, sys

    mode = os.environ.get("FAKE_CHROME_MODE", "ok")
    if mode == "crash":
        sys.stderr.write("fatal: sandbox failed\n")
        sys.exit(1)

    buf = b""
    clicked = False
    while True:
        while b"\0" not in buf:
            chunk = os.read(3, 4096)
            if not chunk:
                sys.exit(0)
            buf += chunk
        raw, _, buf = buf.partition(b"\0")
        msg = json.loads(raw.decode())
        mid, method = msg["id"], msg["method"]
        if method == "Target.createTarget":
            res = {"targetId": "t1"}
        elif method == "Target.attachToTarget":
            res = {"sessionId": "s1"}
        elif method == "Runtime.evaluate":
            expr = msg["params"].get("expression", "")
            if "requestAnimationFrame" in expr:
                res = {"result": {"value": mode != "no-raf"}}
            else:
                res = {"result": {"value": "ok" if clicked else ""}}
        elif method == "Input.dispatchMouseEvent":
            if msg["params"].get("type") == "mouseReleased" and mode != "no-click":
                clicked = True
            res = {}
        elif method == "Browser.close":
            os.write(4, (json.dumps({"id": mid, "result": {}}) + "\0").encode())
            sys.exit(17 if mode == "bad-exit" else 0)
        else:
            res = {}
        os.write(4, (json.dumps({"id": mid, "result": res}) + "\0").encode())
  '';
in
assert lib.hasInfix "chain forward" table;
assert lib.hasInfix "ct status dnat" table;
assert lib.hasInfix "ct direction original ct original proto-dst" table;
assert lib.hasInfix "chain input" table;
assert lib.hasInfix "chain output" table;
assert lib.hasInfix "fwd_vw_orig" guardCheck;
assert lib.hasInfix "/bin/nft list table inet burrow-browser" guardCheck;
pkgs.runCommand "browser-config-check" { } ''
  # Verify browser-guard rejects missing ct original proto-dst rules or wrong UID.
  export FAKE_NFT_TABLE=$PWD/table.nft
  cat >"$FAKE_NFT_TABLE" <<'EOF'
  table inet burrow-browser {
  ${table}
  }
  EOF
  ${guardProbe}

  grep -v 'ct original proto-dst' "$FAKE_NFT_TABLE" >"$PWD/no-orig.nft"
  if FAKE_NFT_TABLE=$PWD/no-orig.nft ${guardProbe} 2>err; then
    echo "browser-guard should fail when ct original proto-dst rules are missing"; exit 1
  fi

  ${pkgs.gnused}/bin/sed 's/meta skuid != 1001/meta skuid != 10010/g' "$FAKE_NFT_TABLE" >"$PWD/wrong-uid.nft"
  if FAKE_NFT_TABLE=$PWD/wrong-uid.nft ${guardProbe} 2>err; then
    echo "browser-guard should fail when UID is 10010 instead of 1001"; exit 1
  fi

  # UID 6080 must not satisfy viewer port 6080 when 6080 is dropped from output rules.
  ${pkgs.gnused}/bin/sed -e 's/meta skuid != 1001/meta skuid != 6080/g' -e 's/{ 9222, 6080 }/9222/g' -e 's/{ 6080, 9222 }/9222/g' "$FAKE_NFT_TABLE" >"$PWD/uid-collide.nft"
  if FAKE_NFT_TABLE=$PWD/uid-collide.nft ${uidCollideProbe} 2>err; then
    echo "browser-guard should fail when UID 6080 collides with missing viewer port 6080"; exit 1
  fi

  export BURROW_BROWSER_CHROME=${fakeChrome}
  export BURROW_BROWSER_SH=${pkgs.bash}/bin/sh
  cli="${pkgs.python3}/bin/python3 -I ${../modules/browser/cli.py}"

  # Passing selftest (must not invoke systemctl or touch CDP port).
  BURROW_BROWSER_SYSTEMCTL=/nonexistent/systemctl $cli selftest --json >ok.json
  ${lib.getExe pkgs.jq} -e '.ok == true' ok.json >/dev/null

  # Fails when animation frames stall.
  if FAKE_CHROME_MODE=no-raf $cli selftest 2>err; then echo "should fail on no-raf"; exit 1; fi
  grep -q 'fewer than two animation frames' err

  # Fails when trusted click is not received.
  if FAKE_CHROME_MODE=no-click $cli selftest 2>err; then echo "should fail on no-click"; exit 1; fi
  grep -q 'trusted click' err

  # Fails and reports last stderr line when browser crashes.
  if FAKE_CHROME_MODE=crash $cli selftest 2>err; then echo "should fail on crash"; exit 1; fi
  grep -q 'sandbox failed' err

  # Fails when browser acknowledges Browser.close but exits non-zero.
  if FAKE_CHROME_MODE=bad-exit $cli selftest 2>err; then echo "should fail on non-zero exit"; exit 1; fi
  grep -q 'exited with status 17' err

  touch $out
''
