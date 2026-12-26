# desktop: opt-in per-session ephemeral X11/Xvnc virtual desktops ("spaces")
# and a stdlib Desktop MCP server (`burrow-desktop-mcp`) complementing
# `burrow.browser`.
#
# - `burrow.browser` = persistent, signed-in, isolated-user headless Chromium.
# - `burrow.desktop` = per-session ephemeral Xvnc desktops for GUI/Electron
#   apps, visual debugging, and human takeover (runs as `burrow.user`, so
#   same-user X11 is NOT an inter-agent security boundary).
#
# Loopback-only by default (watch via SSH tunnel); `tailscale.serve` is opt-in.
# VNC password is read from a runtime secret file (never placed in /nix/store).
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.desktop;
  inherit (config.burrow) user;
  account = config.users.users.${user} or null;
  mainDisplayNum = lib.toInt (lib.removePrefix ":" cfg.mainDisplay);

  commonEnv = ''
    export BURROW_DESKTOP_DIR=${lib.escapeShellArg cfg.socketDir}
    export BURROW_DESKTOP_GEOMETRY=${lib.escapeShellArg cfg.geometry}
    export BURROW_DESKTOP_MAIN_DISPLAY=${lib.escapeShellArg cfg.mainDisplay}
    export BURROW_DESKTOP_MAIN_PORT=${toString cfg.mainVncPort}
    export BURROW_DESKTOP_DISPLAY_BASE=${toString cfg.displayBase}
    export BURROW_DESKTOP_VNC_PORT_BASE=${toString cfg.vncPortBase}
    export BURROW_DESKTOP_MAX_SPACES=${toString cfg.maxSpaces}
    export BURROW_DESKTOP_TAILSCALE_SERVE=${if cfg.tailscale.serve then "1" else "0"}
    export BURROW_DESKTOP_VNC_PASSWORD_FILE=${lib.escapeShellArg cfg.vncPasswordFile}
    export BURROW_DESKTOP_CHROME=${lib.getExe cfg.browserPackage}
    export BURROW_DESKTOP_TAILSCALE=${
      if config.services.tailscale.enable then
        lib.getExe config.services.tailscale.package
      else
        "tailscale"
    }
  '';

  openboxMenu = pkgs.writeText "burrow-desktop-menu.xml" ''
    <?xml version="1.0" encoding="UTF-8"?>
    <openbox_menu xmlns="http://openbox.org/3.4/menu">
      <menu id="root-menu" label="burrow-desktop" execute="/run/current-system/sw/bin/burrow-desktop menu"/>
    </openbox_menu>
  '';

  openboxRc = pkgs.writeText "burrow-desktop-rc.xml" ''
    <?xml version="1.0" encoding="UTF-8"?>
    <openbox_config xmlns="http://openbox.org/3.4/rc">
      <menu><file>${openboxMenu}</file></menu>
      <applications><application class="*"><decor>yes</decor></application></applications>
    </openbox_config>
  '';

  desktopCli = pkgs.writeShellApplication {
    name = "burrow-desktop";
    text = ''
      ${commonEnv}
      export BURROW_DESKTOP_SELF="$0"
      export BURROW_DESKTOP_XVNC=${pkgs.tigervnc}/bin/Xvnc
      export BURROW_DESKTOP_OPENBOX=${pkgs.openbox}/bin/openbox
      export BURROW_DESKTOP_OPENBOX_RC=${openboxRc}
      export BURROW_DESKTOP_VNCVIEWER=${pkgs.tigervnc}/bin/vncviewer
      export BURROW_DESKTOP_VNCPASSWD=${pkgs.tigervnc}/bin/vncpasswd
      export BURROW_DESKTOP_SYSTEMD_RUN=${config.systemd.package}/bin/systemd-run
      export BURROW_DESKTOP_SYSTEMCTL=${config.systemd.package}/bin/systemctl
      export BURROW_DESKTOP_LIBCRYPTO=${pkgs.openssl.out}/lib/libcrypto.so.3
      exec ${pkgs.python3}/bin/python3 -I ${./desktop/space.py} "$@"
    '';
  };

  desktopMcp = pkgs.writeShellApplication {
    name = "burrow-desktop-mcp";
    text = ''
      ${commonEnv}
      export BURROW_DESKTOP_IMPORT=${pkgs.imagemagick}/bin/import
      export BURROW_DESKTOP_XDOTOOL=${pkgs.xdotool}/bin/xdotool
      export BURROW_DESKTOP_XMODMAP=${pkgs.xmodmap}/bin/xmodmap
      export BURROW_DESKTOP_XPROP=${pkgs.xprop}/bin/xprop
      export BURROW_DESKTOP_XWININFO=${pkgs.xwininfo}/bin/xwininfo
      export BURROW_DESKTOP_XDPYINFO=${pkgs.xdpyinfo}/bin/xdpyinfo
      export BURROW_DESKTOP_BASH=${pkgs.bash}/bin/bash
      exec ${pkgs.python3}/bin/python3 -I ${./desktop/mcp.py} "$@"
    '';
  };
in
{
  imports = [
    ./health-options.nix
    (import ./common.nix inputs)
  ];

  options.burrow.desktop = {
    enable = lib.mkEnableOption "per-session ephemeral Xvnc virtual desktops and Desktop MCP server";

    geometry = lib.mkOption {
      type = lib.types.str;
      default = "1440x900";
      description = "Screen resolution for the lobby and per-session Xvnc displays.";
    };

    mainDisplay = lib.mkOption {
      type = lib.types.str;
      default = ":99";
      description = "Shared lobby X display number.";
    };

    mainVncPort = lib.mkOption {
      type = lib.types.port;
      default = 5999;
      description = "Loopback TCP port for the shared lobby VNC server.";
    };

    displayBase = lib.mkOption {
      type = lib.types.ints.positive;
      default = 150;
      description = "Base X display number; space N uses `:(displayBase + N)`.";
    };

    vncPortBase = lib.mkOption {
      type = lib.types.port;
      default = 5910;
      description = "Base loopback VNC port; space N listens on `127.0.0.1:(vncPortBase + N)`.";
    };

    maxSpaces = lib.mkOption {
      type = lib.types.ints.positive;
      default = 40;
      description = "Maximum simultaneous per-session spaces.";
    };

    memoryMax = lib.mkOption {
      type = lib.types.str;
      default = "6G";
      description = "MemoryMax cap applied to each `burrow-space-N.slice`.";
    };

    memorySwapMax = lib.mkOption {
      type = lib.types.str;
      default = "0";
      description = "MemorySwapMax cap applied to each `burrow-space-N.slice` (`0` prevents swapping past MemoryMax).";
    };

    socketDir = lib.mkOption {
      type = lib.types.str;
      default = "/tmp/burrow-desktop";
      description = "Per-user directory holding `ctl.sock` and `by-key/<session-id>` (must match `burrow.agents.spacesDir` when both are enabled).";
    };

    vncPasswordFile = lib.mkOption {
      type = lib.types.str;
      example = "/run/secrets/burrow-vnc-password";
      description = "Path to a plaintext VNC password file readable by `burrow.user` (never in `/nix/store`).";
    };

    browserPackage = lib.mkOption {
      type = lib.types.package;
      default = pkgs.chromium;
      defaultText = lib.literalExpression "pkgs.chromium";
      description = "Browser launched by `open_url` inside ephemeral space profiles.";
    };

    tailscale.serve = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Opt-in: expose active space VNC ports on the tailnet via `tailscale serve`. Defaults to loopback + SSH tunnel.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = account != null && (account.linger or false) == true;
        message = "burrow.desktop requires users.users.${user}.linger = true so user desktop services run headless.";
      }
      {
        assertion = builtins.match "[0-9]+x[0-9]+" cfg.geometry != null;
        message = "burrow.desktop.geometry must look like `1440x900`.";
      }
      {
        assertion = builtins.match ":[0-9]+" cfg.mainDisplay != null;
        message = "burrow.desktop.mainDisplay must look like `:99`.";
      }
      {
        assertion =
          !(mainDisplayNum >= cfg.displayBase + 1 && mainDisplayNum <= cfg.displayBase + cfg.maxSpaces);
        message = "burrow.desktop.mainDisplay overlaps the space display range :(displayBase+1)..:(displayBase+maxSpaces).";
      }
      {
        assertion =
          !(cfg.mainVncPort >= cfg.vncPortBase + 1 && cfg.mainVncPort <= cfg.vncPortBase + cfg.maxSpaces)
          && (cfg.vncPortBase + cfg.maxSpaces <= 65535);
        message = "burrow.desktop.mainVncPort overlaps space VNC ports or vncPortBase + maxSpaces exceeds 65535.";
      }
      {
        assertion =
          lib.hasPrefix "/" cfg.socketDir
          && !(lib.hasSuffix "/" cfg.socketDir)
          && builtins.match ".*[[:space:]\"'\\\\].*" cfg.socketDir == null;
        message = "burrow.desktop.socketDir must be an absolute path without a trailing slash, whitespace, or quotes.";
      }
      {
        assertion =
          lib.hasPrefix "/" cfg.vncPasswordFile && !(lib.hasPrefix "/nix/store/" cfg.vncPasswordFile);
        message = "burrow.desktop.vncPasswordFile must be an absolute secret path outside /nix/store.";
      }
    ];

    fonts.enableDefaultPackages = lib.mkDefault true;

    environment.systemPackages = [
      desktopCli
      desktopMcp
    ];

    # Keep systemd-tmpfiles from removing the live control socket directory.
    systemd.tmpfiles.rules = [ "x ${cfg.socketDir}" ];

    # Per-space memory cap drop-in for `burrow-space-N.slice` (installed via
    # systemd.packages since /etc/systemd/user is a symlink to user-units).
    systemd.packages = [
      (pkgs.writeTextDir "lib/systemd/user/burrow-space-.slice.d/50-burrow-limit.conf" ''
        [Slice]
        MemoryMax=${cfg.memoryMax}
        MemorySwapMax=${cfg.memorySwapMax}
      '')
    ];

    systemd.user.services = {
      burrow-desktop-display = {
        description = "burrow-desktop shared lobby Xvnc display";
        wantedBy = [ "default.target" ];
        unitConfig.ConditionUser = user;
        serviceConfig = {
          ExecStart = "${desktopCli}/bin/burrow-desktop display";
          Restart = "always";
          RestartSec = 2;
          TimeoutStopSec = "15s";
        };
      };

      burrow-desktop-wm = {
        description = "burrow-desktop shared lobby window manager";
        wantedBy = [ "default.target" ];
        after = [ "burrow-desktop-display.service" ];
        requires = [ "burrow-desktop-display.service" ];
        partOf = [ "burrow-desktop-display.service" ];
        unitConfig.ConditionUser = user;
        environment = {
          DISPLAY = cfg.mainDisplay;
          XAUTHORITY = "%t/burrow-desktop/xauth-main";
        };
        serviceConfig = {
          ExecStartPre = "${pkgs.bash}/bin/bash -c 'for _ in $(${pkgs.coreutils}/bin/seq 1 50); do [ -S /tmp/.X11-unix/X${toString mainDisplayNum} ] && [ -r \"$XAUTHORITY\" ] && exit 0; ${pkgs.coreutils}/bin/sleep 0.2; done; exit 1'";
          ExecStart = "${pkgs.openbox}/bin/openbox --config-file ${openboxRc}";
          Restart = "always";
          RestartSec = 2;
          TimeoutStopSec = "15s";
        };
      };

      burrow-desktop-spaced = {
        description = "burrow-desktop per-session spaces daemon";
        wantedBy = [ "default.target" ];
        after = [ "burrow-desktop-display.service" ];
        unitConfig.ConditionUser = user;
        serviceConfig = {
          ExecStart = "${desktopCli}/bin/burrow-desktop daemon";
          Restart = "always";
          RestartSec = 2;
          TimeoutStopSec = "20s";
        };
      };
    };

    # Non-invasive check: verifies the daemon is active, answers `list` without
    # creating a space, and the shared lobby display responds to X11 with its
    # private Xauthority cookie.
    burrow.health.checks.desktop = ''
      uid=$(id -u ${lib.escapeShellArg user}) || exit 1
      systemctl --user -M "${user}@" -q is-active burrow-desktop-spaced.service || {
        echo "burrow-desktop-spaced.service is not active for ${user}" >&2
        exit 1
      }
      runuser -u ${lib.escapeShellArg user} -- env XDG_RUNTIME_DIR="/run/user/$uid" ${desktopCli}/bin/burrow-desktop list >/dev/null || {
        echo "burrow-desktop list failed" >&2
        exit 1
      }
      runuser -u ${lib.escapeShellArg user} -- env XAUTHORITY="/run/user/$uid/burrow-desktop/xauth-main" ${pkgs.coreutils}/bin/timeout 2 ${pkgs.xdpyinfo}/bin/xdpyinfo -display ${lib.escapeShellArg cfg.mainDisplay} >/dev/null 2>&1 || {
        echo "lobby display ${cfg.mainDisplay} did not answer X11" >&2
        exit 1
      }
    '';
  };
}
