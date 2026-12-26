# browser: a Chromium that stays signed in to the owner's accounts, that agents
# can drive over CDP (via `burrow-browser` CLI or `burrow-browser-mcp`) and the
# owner can watch and take over from a phone or laptop via a lightweight CDP
# screencast viewer (over TCP or a Unix socket for `tailscale serve` HTTPS).
#
# Runs Chromium directly in `--headless=new` mode (auto-enabling Intel/Mesa EGL
# hardware rendering when `/dev/dri/renderD128` and `/run/opengl-driver/lib/dri`
# are present, and falling back to `--disable-gpu` on GPU-less hosts/VMs)—no
# Xvnc, no window manager, no noVNC.
#
# Its profile holds the owner's sessions, so it's kept like a secret: its own
# user (`burrow-browser`), mode 0700, outside the data dataset. CDP and the
# viewer's TCP port are guarded by an always-active nftables table: only
# `burrow.user` (and the confined `burrow-browser` viewer for CDP) may connect
# locally, and remote TCP access to the viewer is restricted solely to
# `viewer.interfaces`.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.browser;
  inherit (config.burrow) user;
  inherit (config.networking) hostName;
  account = "burrow-browser";
  stateDir = "/var/lib/${account}";
  runDir = "/run/${account}";
  uid = toString config.users.users.${user}.uid;
  nft = config.networking.nftables.enable;
  # What keeps everyone else off its ports: nothing listens without it.
  guard = if nft then "nftables.service" else "${account}-guard.service";

  ports = lib.concatMapStringsSep ", " toString [
    cfg.cdpPort
    cfg.viewer.port
  ];
  allowedIfaces = lib.concatMapStringsSep ", " (i: ''"${i}"'') ([ "lo" ] ++ cfg.viewer.interfaces);

  # Who may reach the ports, as an nftables table under either firewall. A
  # reject in any base chain is final, so no other chain's accept gets past it:
  # not the firewall's, a trusted interface's, or one Tailscale or another
  # manager puts first in iptables' INPUT later. Checking both `tcp dport` and
  # `ct original proto-dst` across `input` and `forward` also closes DNAT and
  # Docker-published-port bypasses. The table covers IPv4 and IPv6 at once and
  # loads in one transaction.
  rules = ''
    chain output {
      type filter hook output priority filter; policy accept;
      oifname "lo" tcp dport { ${ports} } meta skuid != ${uid} reject with tcp reset
      oifname "lo" meta l4proto tcp ct direction original ct original proto-dst { ${ports} } meta skuid != ${uid} reject with tcp reset
    }
    chain input {
      type filter hook input priority filter; policy accept;
      iifname != "lo" tcp dport ${toString cfg.cdpPort} reject with tcp reset
      iifname != "lo" meta l4proto tcp ct direction original ct original proto-dst ${toString cfg.cdpPort} reject with tcp reset
      iifname != { ${allowedIfaces} } tcp dport ${toString cfg.viewer.port} reject with tcp reset
      iifname != { ${allowedIfaces} } meta l4proto tcp ct direction original ct original proto-dst ${toString cfg.viewer.port} reject with tcp reset
    }
    chain forward {
      type filter hook forward priority filter; policy accept;
      ct status dnat tcp dport ${toString cfg.cdpPort} reject with tcp reset
      ct status dnat meta l4proto tcp ct direction original ct original proto-dst ${toString cfg.cdpPort} reject with tcp reset
      ct status dnat iifname != { ${allowedIfaces} } tcp dport ${toString cfg.viewer.port} reject with tcp reset
      ct status dnat iifname != { ${allowedIfaces} } meta l4proto tcp ct direction original ct original proto-dst ${toString cfg.viewer.port} reject with tcp reset
    }
  '';
  dropTable = ''
    destroy table inet ${account}
  '';
  nftLoad = pkgs.writeText "${account}.nft" (
    dropTable
    + ''
      table inet ${account} {
      ${rules}}
    ''
  );
  nftDrop = pkgs.writeText "${account}-drop.nft" dropTable;

  # Playwright's MCP server saves a file an agent names (a screenshot, a page's
  # text) in the agent's workspace, the checkout it works in, and only the ones
  # it names itself in its output dir. Patched, every file it writes goes to
  # the output dir unless an absolute path is given.
  mcpServer = cfg.mcpPackage.override (args: {
    playwright-test = args.playwright-test.overrideAttrs (old: {
      postInstall = (old.postInstall or "") + ''
        response=$out/lib/node_modules/playwright-core/lib/tools/backend/response.js
        chmod u+w "$response"
        substituteInPlace "$response" --replace-fail \
          'fileName = await this.resolveClientFilename(template.suggestedFilename);' \
          'fileName = await this._context.outputFile(template, { origin: "llm" });'
      '';
    });
  });

  # Zero-idle-token CLI for driving the signed-in browser over CDP.
  cli = pkgs.writeShellApplication {
    name = "burrow-browser";
    text = ''
      export BURROW_BROWSER_CDP_PORT=${toString cfg.cdpPort}
      export BURROW_BROWSER_UNIT=${account}.service
      export BURROW_BROWSER_SYSTEMCTL=${pkgs.systemd}/bin/systemctl
      export BURROW_BROWSER_CHROME=${lib.getExe cfg.package}
      export BURROW_BROWSER_SH=${pkgs.bash}/bin/sh
      exec ${pkgs.python3}/bin/python3 -I ${./browser/cli.py} "$@"
    '';
  };

  # Playwright MCP wrapper: wakes the browser automatically if asleep, then
  # attaches to CDP with outputs confined to $XDG_RUNTIME_DIR/burrow-browser.
  mcp = pkgs.writeShellApplication {
    name = "burrow-browser-mcp";
    text = ''
      ${cli}/bin/burrow-browser wake >/dev/null
      exec ${lib.getExe mcpServer} --cdp-endpoint http://127.0.0.1:${toString cfg.cdpPort} \
        --output-dir "''${XDG_RUNTIME_DIR:?}/burrow-browser" "$@"
    '';
  };

  # Launch Chromium in `--headless=new`, auto-enabling hardware EGL on hosts
  # with `/dev/dri/renderD128` + Mesa drivers and falling back to `--disable-gpu`
  # in GPU-less VMs. Derives a clean non-HeadlessChrome User-Agent from the
  # installed binary's major version so strict sign-in flows (Google, SSO) work.
  launch = pkgs.writeShellScript "${account}-launch" ''
    set -euo pipefail
    ver=$(${lib.getExe cfg.package} --version 2>/dev/null | ${pkgs.gnugrep}/bin/grep -oE '[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+' | ${pkgs.coreutils}/bin/head -n1 || true)
    major="''${ver%%.*}"
    major="''${major:-130}"
    ua="Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/''${major}.0.0.0 Safari/537.36"

    gpu_args=(--disable-gpu)
    if [ -c /dev/dri/renderD128 ] && [ -d /run/opengl-driver/lib/dri ]; then
      gpu_args=(
        --use-gl=angle
        --use-angle=gl-egl
        --enable-webgl
        --ignore-gpu-blocklist
      )
    fi

    exec ${lib.getExe cfg.package} \
      --headless=new \
      --ozone-platform=headless \
      "''${gpu_args[@]}" \
      --user-data-dir=${lib.escapeShellArg "${stateDir}/profile"} \
      --profile-directory=${lib.escapeShellArg cfg.profile} \
      --remote-debugging-port=${toString cfg.cdpPort} \
      --remote-debugging-address=127.0.0.1 \
      --disable-blink-features=AutomationControlled \
      --user-agent="$ua" \
      --password-store=basic \
      --no-first-run \
      --no-default-browser-check \
      --window-size=1280,800 \
      --restore-last-session
  '';

  # Ready once DevTools answers burrow.user, not merely once the socket binds.
  ready = pkgs.writeShellScript "${account}-ready" ''
    until ${lib.getExe pkgs.curl} -fsS -o /dev/null http://127.0.0.1:${toString cfg.cdpPort}/json/version; do
      ${pkgs.coreutils}/bin/sleep 0.2
    done
  '';

  # Closed via `Browser.close` over CDP so Chromium flushes session cookies to
  # disk before exiting; a bare SIGTERM skips that flush.
  close = pkgs.writeShellScript "${account}-close" ''
    set -euo pipefail
    [ -n "''${MAINPID:-}" ] && [[ "$MAINPID" =~ ^[0-9]+$ ]] || {
      echo "${account}-close: MAINPID isn't a process ID" >&2
      exit 2
    }
    version=$(${lib.getExe pkgs.curl} -fsS --max-time 5 --max-filesize 65536 \
      "http://127.0.0.1:${toString cfg.cdpPort}/json/version" 2>/dev/null) || exit 0
    ws=$(printf '%s' "$version" | ${lib.getExe pkgs.jq} -er '.webSocketDebuggerUrl // empty')
    [[ "$ws" == "ws://127.0.0.1:${toString cfg.cdpPort}/"* || "$ws" == "ws://localhost:${toString cfg.cdpPort}/"* ]] || {
      echo "${account}-close: DevTools' WebSocket isn't on port ${toString cfg.cdpPort}" >&2
      exit 1
    }
    printf '{"id":1,"method":"Browser.close"}\n' \
      | ${pkgs.coreutils}/bin/timeout 5 ${lib.getExe pkgs.websocat} -n1 -t "$ws" >/dev/null
    for _ in $(${pkgs.coreutils}/bin/seq 1 200); do
      [ ! -e "/proc/$MAINPID" ] && exit 0
      ${pkgs.coreutils}/bin/sleep 0.1
    done
    echo "${account}-close: the browser was still up 20s after Browser.close" >&2
    exit 1
  '';

  confined = {
    User = account;
    Group = account;
    Slice = "${account}.slice";
    PrivateTmp = true;
    ProtectSystem = "strict";
    ProtectHome = true;
    NoNewPrivileges = true;
    Restart = "always";
    RestartSec = 1;
    TimeoutStopSec = "35s";
  };

  viewerListenHost = if cfg.viewer.interfaces == [ ] then "127.0.0.1" else "0.0.0.0";
in
{
  imports = [
    ./health-options.nix
    (import ./common.nix inputs)
  ];

  options.burrow.browser = {
    enable = lib.mkEnableOption "a signed-in browser on the machine that agents drive and the owner watches";

    autoStart = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Whether to start Chromium (`burrow-browser.service`) automatically at
        boot. When false, the firewall guard still loads at boot while Chromium
        wakes on demand via `burrow-browser`, `burrow-browser-mcp`, or the
        viewer.
      '';
    };

    idleTimeout = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 900;
      description = ''
        Seconds of inactivity (no connected viewer WebSocket and no established
        CDP clients) before `burrow-browser-viewer` gracefully stops
        `burrow-browser.service` (flushing cookies via `Browser.close`). Set to
        `0` to disable idle shutdown.
      '';
    };

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.chromium;
      defaultText = lib.literalExpression "pkgs.chromium";
      description = "The browser. It has to speak CDP and `--headless=new`: Chromium or Chrome.";
    };

    mcpPackage = lib.mkOption {
      type = lib.types.package;
      default = pkgs.playwright-mcp;
      defaultText = lib.literalExpression "pkgs.playwright-mcp";
      description = "Playwright's MCP server (`burrow-browser-mcp`), patched so agent-named files also land in `$XDG_RUNTIME_DIR/burrow-browser`.";
    };

    profile = lib.mkOption {
      type = lib.types.strMatching "[^/]+";
      default = "Default";
      example = "Profile 1";
      description = "The Chromium profile directory name under ${stateDir}/profile holding the owner's logins.";
    };

    cdpPort = lib.mkOption {
      type = lib.types.port;
      default = 9222;
      description = "The browser's DevTools port on 127.0.0.1, restricted to burrow.user and burrow-browser.";
    };

    viewer = {
      autoStart = lib.mkOption {
        type = lib.types.bool;
        default = cfg.autoStart;
        defaultText = lib.literalExpression "config.burrow.browser.autoStart";
        description = ''
          Whether to start the lightweight CDP screencast viewer at boot. Set
          `true` with `autoStart = false` to keep the viewer ready (e.g. behind
          `tailscale serve` HTTPS) while Chromium itself wakes on demand and
          sleeps when idle.
        '';
      };

      port = lib.mkOption {
        type = lib.types.port;
        default = 6080;
        description = "TCP port for the viewer (loopback-only unless `viewer.interfaces` is non-empty).";
      };

      socketPath = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = "${runDir}/viewer.sock";
        description = ''
          Unix domain socket path for the viewer (mode `0660`, owned by
          `burrow-browser:burrow-browser`), suitable for `tailscale serve
          unix:...` HTTPS proxying without exposing any TCP port on network
          interfaces. Set to `null` to disable.
        '';
      };

      interfaces = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [ "tailscale0" ];
        description = ''
          Network interfaces on which the viewer's TCP port is reachable. Empty
          keeps TCP bound to 127.0.0.1 only (recommended when exposing via
          `tailscale serve unix:/run/burrow-browser/viewer.sock`).
        '';
      };

      origins = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = map (h: "http://${h}:${toString cfg.viewer.port}") [
          "localhost"
          "127.0.0.1"
          hostName
        ];
        defaultText = lib.literalExpression ''map (h: "http://''${h}:''${toString cfg.viewer.port}") [ "localhost" "127.0.0.1" config.networking.hostName ]'';
        description = ''
          Allowed `Origin` values for the viewer's `/ws` WebSocket endpoint
          (include your `https://<host>.<tailnet>.ts.net:<port>` origin when
          fronting via `tailscale serve`).
        '';
      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = config.networking.firewall.enable;
        message = "burrow.browser needs networking.firewall: it keeps every user but burrow.user off the browser's ports.";
      }
      {
        assertion = config.users.users.${user}.uid != null;
        message = "burrow.browser needs burrow.user to have a fixed uid: the firewall lets only that uid reach the browser.";
      }
    ];

    users.users.${account} = {
      isSystemUser = true;
      group = account;
      extraGroups = [ "render" ];
      home = stateDir;
    };
    users.groups.${account} = { };

    # Without fonts every page is boxes.
    fonts.enableDefaultPackages = lib.mkDefault true;

    # Allow burrow.user (CLI, MCP, and the confined viewer) to wake/stop
    # burrow-browser units cleanly without sudo or password prompts.
    security.polkit.enable = true;
    security.polkit.extraConfig = ''
      polkit.addRule(function(action, subject) {
        if (action.id == "org.freedesktop.systemd1.manage-units" &&
            (action.lookup("unit") == "${account}.service" ||
             action.lookup("unit") == "${account}-viewer.service") &&
            subject.user == "${user}") {
          return polkit.Result.YES;
        }
      });
    '';

    environment.systemPackages = [
      cli
      mcp
    ];

    systemd.slices.${account}.description = "The signed-in browser";

    systemd.services = {
      "${account}" = {
        description = "The signed-in browser";
        wantedBy = lib.mkIf cfg.autoStart [ "multi-user.target" ];
        bindsTo = [ guard ];
        after = [ guard ];
        environment.HOME = stateDir;
        serviceConfig = confined // {
          StateDirectory = account;
          StateDirectoryMode = "0700";
          ExecStop = "+${pkgs.util-linux}/bin/runuser -u ${user} -- ${close}";
          ExecStartPost = "+${pkgs.util-linux}/bin/runuser -u ${user} -- ${ready}";
          TimeoutStartSec = "10min";
          ExecStart = "${launch}";
        };
      };

      "${account}-viewer" = {
        description = "The owner's view of the browser (CDP screencast)";
        wantedBy = lib.mkIf cfg.viewer.autoStart [ "multi-user.target" ];
        bindsTo = [ guard ];
        after = [ guard ];
        serviceConfig = confined // {
          # Run as burrow.user (so CDP's uid guard allows it without hardcoding
          # a numeric uid for burrow-browser), confined away from /home, /data,
          # and the browser's raw profile directory.
          User = user;
          Group = account;
          InaccessiblePaths = [
            "-/data"
            "-${stateDir}"
          ];
          RuntimeDirectory = account;
          RuntimeDirectoryMode = "0750";
          ExecStart = lib.escapeShellArgs (
            [
              "${pkgs.python3}/bin/python3"
              "-I"
              "${./browser/viewer.py}"
              "--cdp-port"
              (toString cfg.cdpPort)
              "--listen-host"
              viewerListenHost
              "--port"
              (toString cfg.viewer.port)
              "--browser-unit"
              "${account}.service"
              "--systemctl"
              "${pkgs.systemd}/bin/systemctl"
              "--ss-bin"
              "${pkgs.iproute2}/bin/ss"
              "--idle-timeout"
              (toString cfg.idleTimeout)
            ]
            ++ lib.optionals (cfg.viewer.socketPath != null) [
              "--unix-socket"
              cfg.viewer.socketPath
            ]
            ++ [ "--origins" ]
            ++ cfg.viewer.origins
          );
        };
      };
    };

    networking.firewall.interfaces = lib.genAttrs cfg.viewer.interfaces (_: {
      allowedTCPPorts = [ cfg.viewer.port ];
    });
    systemd.services."${account}-guard" = lib.mkIf (!nft) {
      description = "Keep everyone but ${user} off the browser's ports";
      wantedBy = [ "multi-user.target" ];
      reloadIfChanged = true;
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${pkgs.nftables}/bin/nft -f ${nftLoad}";
        ExecReload = "${pkgs.nftables}/bin/nft -f ${nftLoad}";
        ExecStopPost = "${pkgs.nftables}/bin/nft -f ${nftDrop}";
      };
    };
    networking.nftables.tables.${account} = lib.mkIf nft {
      family = "inet";
      content = rules;
    };

    burrow.health.checks.browser-guard = ''
      ${
        lib.optionalString (!nft)
          "systemctl -q is-active ${account}-guard.service || { echo '${account}-guard.service is not active' >&2; exit 1; }\n"
      }out=$(${pkgs.nftables}/bin/nft list table inet ${account} 2>/dev/null) || { echo "nft table inet ${account} is missing" >&2; exit 1; }
      printf '%s\n' "$out" | ${pkgs.gawk}/bin/awk \
        -v uid="${uid}" \
        -v cdp="${toString cfg.cdpPort}" \
        -v viewer="${toString cfg.viewer.port}" '
        function has_num(s, n) { return s ~ ("(^|[^0-9])" n "([^0-9]|$)") }
        function has_uid(s)    { return s ~ ("meta skuid != " uid "([[:space:]]|$)") }
        function is_orig(s)    { return s ~ /ct direction original/ && s ~ /ct original proto-dst/ }
        function dport_has(s, n) {
          return match(s, /tcp dport[[:space:]]*(\{[^}]*\}|[0-9]+)/) && has_num(substr(s, RSTART, RLENGTH), n)
        }
        function orig_has(s, n) {
          return is_orig(s) && match(s, /ct original proto-dst[[:space:]]*(\{[^}]*\}|[0-9]+)/) && has_num(substr(s, RSTART, RLENGTH), n)
        }
        /^[[:space:]]*chain output[[:space:]]*\{/  { c="output"; next }
        /^[[:space:]]*chain input[[:space:]]*\{/   { c="input"; next }
        /^[[:space:]]*chain forward[[:space:]]*\{/ { c="forward"; next }
        /^[[:space:]]*\}/                          { c=""; next }
        c=="output" && has_uid($0) && /reject/ {
          if (dport_has($0, cdp) && dport_has($0, viewer)) out_dport=1
          if (orig_has($0, cdp) && orig_has($0, viewer))   out_orig=1
        }
        c=="input" && /reject/ {
          if (dport_has($0, cdp))    in_cdp_dport=1
          if (orig_has($0, cdp))     in_cdp_orig=1
          if (dport_has($0, viewer)) in_vw_dport=1
          if (orig_has($0, viewer))  in_vw_orig=1
        }
        c=="forward" && /ct status dnat/ && /reject/ {
          if (dport_has($0, cdp))    fwd_cdp_dport=1
          if (orig_has($0, cdp))     fwd_cdp_orig=1
          if (dport_has($0, viewer)) fwd_vw_dport=1
          if (orig_has($0, viewer))  fwd_vw_orig=1
        }
        END {
          exit !(out_dport && out_orig &&
                 in_cdp_dport && in_cdp_orig && in_vw_dport && in_vw_orig &&
                 fwd_cdp_dport && fwd_cdp_orig && fwd_vw_dport && fwd_vw_orig)
        }
      ' || { echo "nft table inet ${account} is missing required guard rules" >&2; exit 1; }
    '';
  };
}
