# events: what happens on GitHub, or on this machine, starts the work it
# calls for within seconds (crates/burrow-events). Nothing here runs on a timer
# but the hourly catch-up, for what no event reports.
#
# GitHub posts each repo's events to https://HOST/PATH (each repo's hook,
# and autoland's App's own for a repo just made, burrow-upkeep's hook.rs); nginx passes them to burrow-events,
# which checks each one's signature and starts the pass of every handler that
# takes that event, for that repo. Things on this machine kick a handler on
# the local port (`curl -d '' http://127.0.0.1:KICKPORT/kick/HANDLER/OWNER/REPO`),
# and a pass books its own next one for when a wait it saw ends.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.events;
  inherit (lib) mkOption types;
  # Where a handler's layer comes from, by default: its unit's.
  units' = config.systemd.services;

  # Deliveries come in only where GitHub can reach the machine.
  hooked = cfg.host != null;
  # The socket they come in on is systemd's, so none is refused while the
  # service restarts. Named by its port: a switch never restarts a socket
  # that changed, but does replace one by another name.
  socket = "burrow-events-deliveries-${toString cfg.port}";
  forwarding = cfg.landing.record != null && cfg.landing.forward != null;
  configFile = pkgs.writeText "burrow-events.json" (
    builtins.toJSON {
      inherit (cfg) kickPort;
      # The pipeline switch: below a handler's layer it gets nothing.
      pipeline = config.burrow.pipeline.file;
      deliveries = hooked;
      # Who lands each repo (Conary#313): the record burrow-landing keeps,
      # read again at every delivery, kick and pass.
      # Where deliveries wait for conaryd to take them (crates/burrow-events'
      # outbox.rs), under the state that survives a reboot.
      landing =
        if cfg.landing.record == null then
          null
        else
          {
            inherit (cfg.landing) record forward;
            outbox = if forwarding then cfg.landing.outbox else null;
          };
      handlers = lib.mapAttrs (name: h: {
        inherit (h)
          events
          unit
          layer
          wake
          ownStatuses
          ownLabels
          pullRequestActions
          perRepo
          repos
          pushes
          branches
          issueTitles
          gap
          yieldTo
          landing
          ;
        issueDir = if h.issueNumbers then "${issueDir}/${name}" else null;
      }) cfg.handlers;
    }
  );
  # Where a pass is told its issues (`issueNumbers`): burrow-events' own
  # runtime directory, gone with it, so nothing it told outlives it.
  issueDir = "/run/burrow-events";
  told = lib.filterAttrs (_: h: h.issueNumbers) cfg.handlers;
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-events;
  units = lib.mapAttrsToList (_: h: h.unit) cfg.handlers;
  # Each one best-effort: burrow-events down (restarting, say) runs every
  # full pass when it starts anyway.
  kickAll = lib.concatMapStrings (name: ''
    curl -fsS -m 10 -d "" ${cfg.kick}/${name} >/dev/null || echo "couldn't kick ${name}" >&2
  '') (lib.attrNames cfg.handlers);
in
{
  imports = [
    (import ./common.nix inputs)
    {
      key = "burrow/health";
      imports = [ (import ./health.nix inputs) ];
    }
  ];

  options.burrow.events = {
    enable = mkOption {
      type = types.bool;
      # A module that registers a handler has no other way to run it.
      default = cfg.handlers != { };
      defaultText = lib.literalExpression "config.burrow.events.handlers != { }";
      description = ''
        Whether to run burrow-events: GitHub's webhook deliveries, local
        kicks and the passes' own wake-ups start each handler's pass. nginx
        on this machine has to serve `host` over HTTPS. On whenever a module
        registers a handler, since that's the only thing that runs it.
      '';
    };

    host = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "example.org";
      description = ''
        The nginx virtual host GitHub reaches this machine at: the hooks' URL
        is https://HOST/PATH. Without one (and `secretFile`), no deliveries
        come in, and passes start only on kicks, wake-ups and the catch-up.
        The steward (burrow.autoland) needs both.
      '';
    };

    path = mkOption {
      type = types.str;
      default = "/burrow/hook";
      description = "Where on `host` the deliveries go; nginx passes them to burrow-events.";
    };

    port = mkOption {
      type = types.port;
      default = 8787;
      description = "The local port burrow-events takes deliveries on, from nginx (127.0.0.1 only).";
    };

    kickPort = mkOption {
      type = types.port;
      default = 8788;
      description = "The local port it takes kicks on (127.0.0.1 only; nginx never passes anything to it).";
    };

    secretFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/run/secrets/burrow-webhook";
      description = ''
        A root-only file holding the secret GitHub signs each delivery with: a
        delivery signed with anything else is turned away. The steward gives
        it to every repo's hook, so changing it re-sets them.
      '';
    };

    handlers = mkOption {
      default = { };
      description = ''
        What burrow-events starts, by name (the NAME a kick gives). UNIT.service
        is the handler's full pass and UNIT@.service, a template, its pass over
        the one repo its instance names (`%I` is OWNER/REPO), unless `perRepo`
        is off.
      '';
      type = types.attrsOf (
        types.submodule (
          { config, ... }: {
            options = {
              events = mkOption {
                type = types.listOf types.str;
                description = "The GitHub events (X-GitHub-Event) that start the repo's pass.";
              };
              unit = mkOption {
                type = types.str;
                description = "The units' name, without @ or .service.";
              };
              layer = mkOption {
                type = types.enum [
                  "essential"
                  "train"
                  "proofs"
                  "review"
                  "jobs"
                ];
                default =
                  let
                    l = units'.${config.unit}.burrow.pipeline.layer or null;
                  in
                  if l != null then l else "jobs";
                defaultText = lib.literalExpression ''config.systemd.services.''${unit}.burrow.pipeline.layer (or "jobs" when unclassified)'';
                description = ''
                  The pipeline layer its passes are in (modules/pipeline.nix): below
                  it, burrow-events starts none of them and takes no delivery, kick
                  or wake-up for it. Its unit's own layer, unless a unit with a
                  life of its own apart from the events (one run by hand too) says
                  otherwise here.
                '';
              };
              perRepo = mkOption {
                type = types.bool;
                default = true;
                description = ''
                  Whether the handler has a pass over one repo (UNIT@.service). Off,
                  a repo's event starts its full pass, and UNIT.service is all
                  there is.
                '';
              };
              repos = mkOption {
                type = types.nullOr (types.listOf types.str);
                default = null;
                example = [ "sam/homelab" ];
                description = ''
                  The repos (OWNER/NAME, case-blind) whose deliveries and kicks
                  start the handler's passes. null: every repo; [ ]: none, so only
                  full passes (a kick, the catch-up).
                '';
              };
              pushes = mkOption {
                type = types.enum [
                  "any"
                  "default"
                ];
                default = "any";
                description = ''
                  Which pushes count, if `events` has push: to any branch, or only
                  to the repo's default branch (a merge, say).
                '';
              };
              branches = mkOption {
                type = types.nullOr (types.listOf types.str);
                default = null;
                example = [ "renovate/*" ];
                description = ''
                  For the events about a branch other than a push (a pull
                  request's head, the commit a check suite or status is for): only
                  those about one of these branches count (globs). An event about
                  no branch (an issue, a comment) always does. null: every branch.
                '';
              };
              issueTitles = mkOption {
                type = types.nullOr (types.listOf types.str);
                default = null;
                example = [
                  "Dependency Dashboard"
                  "flaky: *"
                ];
                description = ''
                  For `issues` events (an issue opened, edited, closed ...): only
                  those about an issue whose title matches one of these globs
                  (`*`, `?`, `[...]`; case counts) count. null: every issue.
                  Comments are `issue_comment`, which this doesn't touch.
                '';
              };
              issueNumbers = mkOption {
                type = types.bool;
                default = false;
                description = ''
                  Whether the repo's pass is told which issues its `issues` and
                  `issue_comment` events were about, so it can look at those
                  alone rather than list every issue. While such a pass runs,
                  the file its unit's BURROW_EVENTS_ISSUES names holds their
                  numbers, one a line; it isn't there for a pass that looks at
                  everything (a kick, a wake-up, a retry, an issue deleted or
                  moved, another event due with them, a hand run). Needs
                  `perRepo`.
                '';
              };
              ownStatuses = mkOption {
                type = types.listOf types.str;
                default = [ ];
                description = ''
                  The commit status contexts the handler's passes post themselves
                  (the steward's `review-settled`): a `status` delivery for one
                  is no news to it, so it starts none of its passes. Other
                  handlers still get it.
                '';
              };
              ownLabels = mkOption {
                type = types.listOf types.str;
                default = [ ];
                description = ''
                  The labels the handler's passes put on PRs and take off
                  themselves (the steward's stage labels): a `pull_request`
                  delivery that one went on or came off is no news to it, so it
                  starts none of its passes. Other labels, and other handlers,
                  still count.
                '';
              };
              pullRequestActions = mkOption {
                type = types.nullOr (types.listOf types.str);
                default = null;
                example = [ "closed" ];
                description = ''
                  For `pull_request` events: only these actions count. A handler
                  that reads a PR only when it ends (a PR closing an issue)
                  takes `closed`; relabels and pushes then start nothing. null:
                  every action.
                '';
              };
              wake = mkOption {
                type = types.nullOr types.str;
                default = null;
                description = ''
                  A JSON file, {"OWNER/REPO": epoch}, the handler's passes write:
                  when each repo next needs a pass. Every handler's file is read
                  after any handler's pass ends (including failures), and when
                  burrow-events starts. One handler can publish another's wakes
                  without an HTTP kick; their saved deadlines are preserved.
                '';
              };
              gap = mkOption {
                type = types.ints.positive;
                default = 20;
                description = ''
                  Seconds one of its passes (over a repo, or its full pass)
                  starts after the last, at least: what events, kicks and
                  wake-ups in between come to. A handler whose passes read a lot
                  of GitHub, on events that come thick and fast, sets a longer
                  one.
                '';
              };
              landing = mkOption {
                type = types.bool;
                default = false;
                description = ''
                  Whether this is the steward's: it takes a repo's deliveries,
                  kicks and wake-ups only while burrow.events.landing.record
                  says the steward holds the repo's landing (a handover away
                  included, so its passes let go of their work). Once conaryd
                  holds it they're conaryd's, and a wake-up booked before is
                  spent without a pass, so the two never land at once.
                '';
              };
              yieldTo = mkOption {
                type = types.nullOr types.str;
                default = null;
                example = "autoland";
                description = ''
                  Another handler whose passes share a lock with this one's:
                  the two go in the order their passes fell due, that one's
                  first on a tie. A pass of this one's waits for that one's pass
                  that runs and those that fell due before it, and looks again
                  as each ends; that one, in turn, starts none while one of this
                  one's runs, nor one that fell due after a pass of this one's
                  that waits. So neither starts a pass that finds the lock held,
                  and neither waits for more than the passes booked ahead of
                  its own. For work that only carries on what the other's
                  passes started (the steward's continuations): a pass over new
                  work waits for at most one of its slices. That handler must
                  yield to none itself.
                '';
              };
            };
          }
        )
      );
    };

    landing = {
      record = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          The landing record (burrow-landing's, Conary#313): who lands each
          repo's PRs, the steward or conaryd. Null: the steward lands every
          repo's, and nothing goes to conaryd.
        '';
      };
      forward = mkOption {
        type = types.nullOr types.port;
        default = null;
        description = ''
          conaryd's webhook port on 127.0.0.1: each signed delivery about a
          repo the record gives conaryd (and no handover under way) goes on
          to it as GitHub sent it, body and signature. It's held in
          `outbox` before GitHub is answered (502 only if it couldn't be),
          and sent from there until conaryd takes it, across conaryd's
          restarts and burrow-events' own. Null: none goes.
        '';
      };
      outbox = mkOption {
        type = types.str;
        readOnly = true;
        default = "${config.burrow.stateDir}/events-outbox";
        defaultText = lib.literalExpression ''"''${config.burrow.stateDir}/events-outbox"'';
        description = ''
          Where deliveries for conaryd wait until it takes them: one file
          each, sent oldest first, and one it hasn't taken in nearly a day
          (its memory of delivery ids) given up with a `not taken by
          conaryd` line in burrow-events' log.
        '';
      };
      events = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = "The events conaryd takes, which every repo's hook sends too (hookEvents) while it's forwarded to.";
      };
    };

    url = mkOption {
      type = types.nullOr types.str;
      readOnly = true;
      default = if hooked then "https://${cfg.host}${cfg.path}" else null;
      defaultText = lib.literalExpression ''"https://''${host}''${path}"'';
      description = "The hooks' URL, if the machine takes deliveries.";
    };

    kick = mkOption {
      type = types.str;
      readOnly = true;
      default = "http://127.0.0.1:${toString cfg.kickPort}/kick";
      defaultText = lib.literalExpression ''"http://127.0.0.1:''${toString kickPort}/kick"'';
      description = "Where to kick a handler: POST to KICK/HANDLER or KICK/HANDLER/OWNER/REPO.";
    };

    hookEvents = mkOption {
      type = types.listOf types.str;
      readOnly = true;
      default = lib.unique (
        lib.sort lib.lessThan (
          lib.concatMap (h: h.events) (lib.attrValues cfg.handlers)
          ++ lib.optionals (cfg.landing.forward != null) cfg.landing.events
        )
      );
      description = "Every event a handler takes, and conaryd's while it's forwarded to: what each repo's hook sends.";
    };
  };

  config = lib.mkMerge [
    # A switch never restarts a handler's pass itself, whether or not the event
    # daemon runs: the handlers' units are defined by their modules either way.
    {
      systemd.services = lib.listToAttrs (
        lib.concatMap (
          h:
          map (unit: lib.nameValuePair unit { restartIfChanged = false; }) (
            [ h.unit ] ++ lib.optional h.perRepo "${h.unit}@"
          )
        ) (lib.attrValues cfg.handlers)
      );
    }
    (lib.mkIf cfg.enable (
      lib.mkMerge [
        {
          assertions = [
            {
              assertion = (cfg.host == null) == (cfg.secretFile == null);
              message = "burrow.events: deliveries need both host and secretFile (or neither, for none).";
            }
          ]
          ++ lib.mapAttrsToList (name: h: {
            assertion = h.perRepo;
            message = "burrow.events.handlers.${name}: issueNumbers tells a pass over one repo its issues, so it needs perRepo.";
          }) told;

          burrow.health.checks.events = lib.mkDefault (
            let
              burrowSettings = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-settings;
              pipelineCfg = pkgs.writeText "burrow-events-pipeline.json" (
                builtins.toJSON {
                  overlay = "${config.burrow.stateDir}/settings/overlay.json";
                  pipeline = config.burrow.pipeline.file;
                }
              );
            in
            ''
              systemctl -q is-active burrow-pipeline.service || exit 1
              status=$(${burrowSettings}/bin/burrow-settings ${pipelineCfg} pipeline status) || exit 1
              layers=''${status##*$'\n'}
              case "$layers" in
                "Layers: train on,"*) systemctl -q is-active burrow-events.service ;;
                "Layers: train off,"*) ;;
                *) exit 1 ;;
              esac
            ''
          );

          users.users.burrow-events = {
            isSystemUser = true;
            group = "burrow-events";
          };
          users.groups.burrow-events = { };

          systemd.tmpfiles.settings.burrow.${cfg.landing.outbox}.d = lib.mkIf forwarding {
            mode = "0700";
            user = "burrow-events";
            group = "burrow-events";
          };

          # Holds what GitHub sends while burrow-events is down for a switch, a
          # new secret or a crash: GitHub never sends again one that was refused.
          systemd.sockets.${socket} = lib.mkIf hooked {
            burrow.pipeline.layer = "train";
            description = "burrow-events: where GitHub's deliveries wait for it";
            wantedBy = [ "sockets.target" ];
            socketConfig = {
              ListenStream = "127.0.0.1:${toString cfg.port}";
              Service = "burrow-events.service";
            };
          };

          systemd.services.burrow-events = {
            burrow.pipeline.layer = "train";
            description = "burrow-events: a pass on each GitHub event, kick or wake-up";
            # A switch stops a changed service's socket along with it, unless the
            # switch only restarts the service.
            stopIfChanged = lib.mkIf hooked false;
            requires = lib.optional hooked "${socket}.socket";
            # burrow-events starts every handler's pass via polkit as soon as it
            # starts; ordering after polkit avoids boot-time D-Bus timeouts under load.
            wants = [ "polkit.service" ];
            after = [
              "network.target"
              "polkit.service"
            ]
            ++ lib.optional hooked "${socket}.socket";
            wantedBy = [ "multi-user.target" ];
            path = [ config.systemd.package ];
            environment.EVENTS_CONFIG = "${configFile}";
            serviceConfig = {
              User = "burrow-events";
              ExecStart = "${package}/bin/burrow-events";
              Restart = "always";
              RestartSec = 5;
              # A stop tells only the service, which answers what it took before it
              # exits (crates/burrow-events' taken.rs): a systemctl of its own
              # killed meanwhile would read as that pass failed.
              KillMode = "mixed";
              # Each told handler's DIR/INSTANCE, which its pass (another user)
              # reads.
              RuntimeDirectory = lib.mkIf (told != { }) "burrow-events";
              RuntimeDirectoryMode = lib.mkIf (told != { }) "0755";
              ProtectSystem = "strict";
              ReadWritePaths = lib.mkIf forwarding [ cfg.landing.outbox ];
              # stateDir (pipeline.json, wake files, landing record) may live under
              # or symlink into /home; ProtectSystem = "strict" keeps /home read-only.
              ProtectHome = "read-only";
              PrivateTmp = true;
              NoNewPrivileges = true;
              RestrictAddressFamilies = [
                "AF_INET"
                "AF_INET6"
                "AF_UNIX"
              ];
            }
            // lib.optionalAttrs hooked {
              LoadCredential = "webhook:${cfg.secretFile}";
              Sockets = "${socket}.socket";
              StandardInput = "socket";
              # Both follow stdin unless said.
              StandardOutput = "journal";
              StandardError = "journal";
            };
          };

          # A new secret (secretFile written, or replaced as sops does) restarts the
          # service, which reads it only when it starts. Its catch-up full passes
          # then give every repo's hook the new one: so the restart waits for any
          # full pass already running, which read the old one and would start
          # nothing new if asked again while it runs.
          systemd.paths.burrow-events-secret = lib.mkIf hooked {
            burrow.pipeline.layer = "train";
            wantedBy = [ "multi-user.target" ];
            pathConfig.PathChanged = cfg.secretFile;
          };
          systemd.services.burrow-events-secret = lib.mkIf hooked {
            burrow.pipeline.layer = "train";
            description = "burrow-events: restart for a new webhook secret";
            # It waits out the handlers' passes, so a switch leaves it be too.
            restartIfChanged = false;
            after = map (u: "${u}.service") units;
            path = [ config.systemd.package ];
            script = "systemctl try-restart burrow-events.service";
            serviceConfig.Type = "oneshot";
          };

          # The only timer: a full pass of every handler each hour, for what no
          # event reports. A delivery GitHub couldn't make (this machine down, or
          # nginx) is never sent again, and a repo made on a user account sends
          # nothing before its first pass gives it a hook. A pass that has nothing
          # to do asks GitHub for little: one listing, a few points. With no
          # handlers there's nothing to pass over.
          systemd.services.burrow-events-catch-up = lib.mkIf (cfg.handlers != { }) {
            burrow.pipeline.layer = "train";
            description = "burrow-events: a full pass of every handler, for what no event reported";
            path = [ pkgs.curl ];
            script = kickAll;
            serviceConfig = {
              Type = "oneshot";
              User = "burrow-events";
            };
          };
          burrow.timerReason.burrow-events-catch-up = lib.mkIf (
            cfg.handlers != { }
          ) "a delivery GitHub couldn't make is never sent again, and no event says one was lost";
          systemd.timers.burrow-events-catch-up = lib.mkIf (cfg.handlers != { }) {
            burrow.pipeline.layer = "train";
            wantedBy = [ "timers.target" ];
            timerConfig.OnCalendar = "hourly";
          };

          # burrow-events starts the handlers' passes, and nothing else.
          security.polkit.enable = true;
          security.polkit.extraConfig = ''
            polkit.addRule(function(action, subject) {
              if (action.id != "org.freedesktop.systemd1.manage-units" || subject.user != "burrow-events"
                  || action.lookup("verb") != "start") return polkit.Result.NOT_HANDLED;
              var unit = action.lookup("unit"), units = ${builtins.toJSON units};
              for (var i = 0; i < units.length; i++) {
                if (unit == units[i] + ".service") return polkit.Result.YES;
                if (unit.indexOf(units[i] + "@") == 0 && unit.slice(-8) == ".service") return polkit.Result.YES;
              }
              return polkit.Result.NOT_HANDLED;
            });
          '';

          services.nginx.virtualHosts = lib.mkIf hooked {
            ${cfg.host}.locations.${cfg.path} = {
              proxyPass = "http://127.0.0.1:${toString cfg.port}";
              extraConfig = "client_max_body_size 25m;";
            };
          };
        }
        {
          # A switch that changes a handler's units (its code, its settings, its
          # tools) starts its full pass then and there, rather than at its next
          # event or the catch-up: renovate-sweep's fix for majors handed over too
          # early went live and sat idle until one came. A switch restarts an
          # active unit that changed, and each of these stays active, with a
          # handler's units in its triggers, so its start is the kick. Not at boot:
          # burrow-events' own start runs every full pass then.
          #
          # So a switch never restarts a handler's pass itself: it leaves a running
          # one be, and the kick runs the next, the new unit's. Restarting it would
          # have the switch wait out a pass of minutes, or one ordered after another
          # pass (renovate-sweep after renovate), past its deadline, and revert.
          systemd.services = lib.mkMerge [
            # A told handler's pass over a repo finds its issues in its instance's
            # file (%i, as burrow-events escapes the repo), when there are some.
            (lib.mapAttrs' (
              name: h:
              lib.nameValuePair "${h.unit}@" {
                environment.BURROW_EVENTS_ISSUES = "${issueDir}/${name}/%i";
              }
            ) told)
            (lib.mapAttrs' (
              name: h:
              lib.nameValuePair "burrow-events-switched-${name}" {
                description = "burrow-events: a full pass of ${name} when a switch changes it";
                burrow.pipeline.layer = h.layer;
                wantedBy = [ "multi-user.target" ];
                after = [ "burrow-events.service" ];
                restartTriggers = map (u: config.systemd.units.${u}.unit) (
                  [ "${h.unit}.service" ] ++ lib.optional h.perRepo "${h.unit}@.service"
                );
                path = [
                  pkgs.curl
                  config.systemd.package
                ];
                script = ''
                  [ "$(systemctl is-system-running || true)" = starting ] && exit 0
                  curl -fsS -m 10 -d "" ${cfg.kick}/${name} >/dev/null || echo "couldn't kick ${name}" >&2
                '';
                serviceConfig = {
                  Type = "oneshot";
                  RemainAfterExit = true;
                  User = "burrow-events";
                };
              }
            ) cfg.handlers)
          ];
        }
      ]
    ))
  ];
}
