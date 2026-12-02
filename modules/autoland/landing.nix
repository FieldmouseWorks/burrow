# Who lands each repo's PRs: Conary's flow in conaryd (Conary#313), for a
# repo listed in burrow.landing.conaryd once it's given to conaryd with one
# live setting, `settings landing OWNER/REPO conaryd`. Any other repo is
# landed by nobody: the steward that landed them is gone (burrow#1310), and
# the setting no longer hands a repo back to it. The way back from conaryd
# is a pause (`settings pause OWNER/REPO`, or Conary's `cn flow pause`).
#
# burrow-landing (crates/burrow-landing) moves a repo once the one letting
# go has nothing left at work there, and alone writes the record that says
# who holds it (landing/owners.json) and conaryd's events file, whose `repos` are the
# ones the record gives it. Everything that could land reads the record:
# burrow-events (the deliveries of conaryd's repos go on to conaryd),
# conaryd (its events file) and Renovate (which merges only where conaryd
# doesn't hold the repo). Its README and docs/CANON.md ("Landing ownership") say how a handover
# goes.
inputs:
{ config, lib, pkgs, ... }:
let
  inherit (lib) mkOption types;
  cfg = config.burrow.landing;
  autoland = config.burrow.autoland;
  ledger = config.burrow.ledger;
  inherit (config.burrow) stateDir;
  on = cfg.conaryd != [ ];
  dir = "${stateDir}/landing";
  record = cfg.record;
  events = "${dir}/conaryd-events.json";
  # Counts the events file's publications, written after each one; and
  # the count conaryd last started on.
  serial = "${dir}/conaryd-events.serial";
  started = "${dir}/conaryd-started";
  # There while the events file gives conaryd a repo, holding the count of
  # the publication that put it there: conaryd runs only then
  # (crates/burrow-landing).
  given = "${dir}/conaryd-given";
  inherit (ledger.flow) data;
  # The repos' hooks' secret as burrow-events and the hooks have it,
  # trimmed: conaryd reads a secret file's bytes as they are.
  secret = "/run/conary-flow/webhook";
  socket = "/run/conary-flow/conaryd.sock";
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-landing;
  # conaryd's events file for every repo it may have, each reading its own
  # flow configuration (`flow_config`, keyed OWNER/NAME: its shadow's, as
  # the machine renders it live, autoland/shadow.nix),
  # held to Conary's own types as the machine's build loads it (`cn flow
  # settings --events-config`), as the flow configurations are.
  # burrow-landing narrows `repos` and `flow_config` to the ones it gives.
  flowConfigs = lib.genAttrs cfg.conaryd autoland.flow.config;
  flowBases = lib.genAttrs cfg.conaryd autoland.flow.file;
  template = pkgs.runCommand "conaryd-events.json" {
    events = builtins.toJSON {
      listen = "127.0.0.1:${toString cfg.port}";
      # The repos' hooks' secret: GitHub signs each delivery with it, and
      # burrow-events passes them on whole.
      secret_path = secret;
      repos = cfg.conaryd;
      inherit data;
      flow_config = flowConfigs;
      policy = ledger.env.CONARY_POLICY;
      token_command = autoland.flow.token;
      anchor_repo = ledger.anchorRepo;
      worker = "${ledger.package}/bin/cn";
    };
    passAsFile = [ "events" ];
  } ''
    HOME=$TMPDIR ${ledger.package}/bin/cn flow settings --events-config "$eventsPath" >/dev/null
    cp "$eventsPath" "$out"
  '';
  # renovate-run's run lock, where Renovate runs: a repo conaryd doesn't
  # hold, where Renovate merges, is handed over only once no run of it holds
  # that.
  # Another module may declare some of burrow.updates' options without the
  # updates module: Renovate runs only where both are enabled.
  updates = config.burrow.updates or { };
  renovateLock = if (updates.enable or false) && (updates.renovate.enable or false)
    then updates.renovate.runLock else null;
  driver = pkgs.writeText "burrow-landing.json" (builtins.toJSON {
    settings = config.burrow.settings.file;
    inherit data;
    # Without conaryd, a repo the record still gives it (its last one taken
    # off at a deploy) is handed back once the workers it left have exited.
    conaryd = if on then { eventsTemplate = cfg.eventsTemplate; inherit events serial started given; } else null;
    inherit renovateLock;
  });
in
{
  options.burrow.landing = {
    conaryd = mkOption {
      type = types.listOf (types.strMatching "[^/]+/[^/]+");
      default = [ ];
      example = [ "sam/homelab" ];
      description = ''
        Repos (OWNER/NAME) that may be given to conaryd's landing flow with
        `settings landing OWNER/REPO conaryd`. Being listed gives none of
        them to it: the setting does. Each must be shadowed
        (burrow.autoland.shadow), which renders its flow configuration, and
        lands on that. A repo not given to conaryd is landed by nobody.
        Empty, the default, runs no conaryd for landing.
      '';
    };
    record = mkOption {
      type = types.str;
      readOnly = true;
      internal = true;
      default = "${stateDir}/landing/owners.json";
      description = "Who lands each repo now: burrow-landing's record, which every reader acts on.";
    };
    eventsTemplate = mkOption {
      type = types.path;
      readOnly = true;
      internal = true;
      default = template;
      description = "conaryd's events file as rendered, for every repo conaryd may have: burrow-landing narrows it to the ones it gives.";
    };
    port = mkOption {
      type = types.port;
      default = 8093;
      description = ''
        Where conaryd's webhook listener binds on 127.0.0.1: burrow-events
        passes it the deliveries of the repos it lands. Read as conaryd
        starts.
      '';
    };
  };

  config = lib.mkIf autoland.enable (lib.mkMerge [
    {
      # Read wherever autoland is: burrow-events forwards conaryd's repos'
      # deliveries by it.
      burrow.events.landing.record = record;
    }
    # burrow-landing wherever the ledger is, conaryd or not: a repo the
    # record gives conaryd is handed back through it even once the last
    # repo is taken off burrow.landing.conaryd.
    (lib.mkIf ledger.enable {
      systemd.tmpfiles.settings.burrow.${dir}.d = {
        mode = "0755";
        user = ledger.flow.user;
        group = config.users.users.${ledger.flow.user}.group;
      };

      systemd.services.burrow-landing = {
        burrow.pipeline.layer = "train";
        description = "landing: give each repo's landing to conaryd, or take it off, as its setting says";
        # And once as the machine starts, carrying on a handover a
        # shutdown cut short.
        wantedBy = [ "multi-user.target" ];
        # On the flow's state, carried to its user. A switch that changes
        # the carry's unit stops a running one (burrow.ledger's
        # burrow-flow-data says when), which goes on from the record.
        after = [ "burrow-events.service" ] ++ ledger.flow.needs;
        requires = ledger.flow.needs;
        # A switch leaves a running one be: the path unit's next start is
        # the new one, and it goes on from the record.
        restartIfChanged = false;
        # A handover's own steps (the setting, conaryd's restart on the
        # publication) start it several times at
        # once, and a start refused by systemd's default limit (five in ten
        # seconds) fails burrow-landing.path too, which then hears nothing
        # until the timer's backstop. A publication does start one more run
        # (through conaryd-started), but that run publishes nothing new, so
        # a handover ends; the limit stays, well above one, to stop a loop
        # that wouldn't, loudly.
        startLimitIntervalSec = 10;
        startLimitBurst = 30;
        # One of the flow's own units, on its state (burrow.ledger keeps
        # the controller to those).
        environment = ledger.flow.env;
        serviceConfig = {
          Type = "oneshot";
          # The flow's own: it reads conaryd's state, its pass's lock and
          # its workers' locks, and writes conaryd's events file.
          User = ledger.flow.user;
          ExecStart = "${package}/bin/burrow-landing ${driver}";
          # It waits for conaryd's workers in a repo it hands back to
          # exit, each within its job's or proof's own timeout.
          TimeoutStartSec = "${toString (lib.max autoland.jobTimeoutMinutes autoland.proofTimeoutMinutes + 15)}min";
          # A run that fails (a pass of conaryd's that didn't end, a file
          # it couldn't read) goes again from the record.
          Restart = "on-failure";
          RestartSec = "1min";
        };
      };
      # The backstop: a pipeline-only hold's end writes nothing, and a run
      # still waiting on a worker can't hear a change that came meanwhile
      # until it's done (it then goes again on its own).
      burrow.timerReason.burrow-landing = "a backstop: a hold that ends writes nothing to wake the handover (the canon retires it once the hold books its own wake)";
      systemd.timers.burrow-landing = {
        burrow.pipeline.layer = "train";
        wantedBy = [ "timers.target" ];
        timerConfig.OnUnitInactiveSec = "5min";
      };
      systemd.paths.burrow-landing = {
        burrow.pipeline.layer = "train";
        wantedBy = [ "multi-user.target" ];
        pathConfig.PathChanged = [
          config.burrow.settings.effective.overlay
          "/run/current-system"
          # Its last close, as a run of Renovate's ends, frees it.
        ] ++ lib.optional on started ++ lib.optional (renovateLock != null) renovateLock;
      };
    })
    (lib.mkIf on {
      assertions = [{
        assertion = ledger.enable;
        message = "burrow.landing.conaryd: conaryd lands through the ledger: enable burrow.ledger.";
      } {
        assertion = lib.all (r: lib.any (s: lib.toLower s == lib.toLower r) autoland.shadow) cfg.conaryd;
        message = "burrow.landing.conaryd: shadow each repo first (burrow.autoland.shadow), which renders the flow configuration conaryd lands it with.";
      } {
        # Conary's train steps only on its evidence, which a repo's
        # trainNegative renders.
        assertion = !lib.any (f: f.trainWithoutEvidence) (lib.attrValues flowBases);
        message = "burrow.landing.conaryd: ${lib.concatStringsSep ", " (lib.attrNames (lib.filterAttrs (_: f: f.trainWithoutEvidence) flowBases))} run a train with no trainNegative, so no evidence, and conaryd's train steps only on evidence.";
      }];

      burrow.events.landing = {
        forward = cfg.port;
        # What Conary's docs/conaryd.md has a repo's hook send it: its
        # events::EVENTS. A workflow job's start (`in_progress`) is the one
        # event GitHub sends as a check's run leaves the queue, which starts
        # the CI wait's stall clock; a workflow run finishing steps the train.
        events = [ "pull_request" "pull_request_review" "pull_request_review_comment"
          "pull_request_review_thread" "issue_comment" "check_suite" "check_run" "workflow_run" "status"
          "workflow_job" "push" ];
      };

      # Below train, the switch writes this flow's machine pause, as its
      # user with its environment (modules/pipeline.nix).
      burrow.pipeline.flow = {
        unit = "conary-flow.service";
        user = ledger.flow.user;
        cn = "${ledger.package}/bin/cn";
        env = ledger.env // ledger.flow.env // { CONARY_EVENTS_CONFIG = events; };
      };
      systemd.services = {
        # The flow's own conaryd, apart from the socket's (which keeps no
        # network and no token): it takes the deliveries burrow-events
        # passes it and lands the repos its events file lists, as the
        # flow's controller where it has one. Started only once
        # burrow-landing has written that file and given it a repo: being
        # listed in burrow.landing.conaryd gives it none, and with none it
        # neither runs nor reads its credentials, so a machine that has
        # none (the rehearsal's VM) never sees it fail on them. Given a
        # repo without them, it fails, and says so.
        conary-flow = {
          burrow.pipeline.layer = "train";
          description = "landing: Conary's flow, for the repos burrow-landing gives conaryd";
          # And with the carry of the flow's state, after one a worker held
          # off (burrow.ledger.flow.needs).
          wantedBy = [ "multi-user.target" ] ++ ledger.flow.needs;
          # After its configs' render, which it reads at each pass: wanted,
          # not required, so a render a role refused leaves the last good
          # configs read.
          after = [ "network-online.target" ] ++ autoland.flow.needs ++ autoland.flow.render;
          wants = [ "network-online.target" ] ++ autoland.flow.render;
          requires = autoland.flow.needs;
          unitConfig.ConditionPathExists = [ "${ledger.dir}/key.pub" events given ];
          environment = ledger.env // ledger.flow.env // {
            CONARY_SOCKET = socket;
            CONARY_EVENTS_CONFIG = events;
            # Each pass reads the whole ledger on a thread of its own, and
            # glibc gives each thread an arena it keeps: three hours after a
            # restart, with no pass running, 2.2G of the daemon's 2.4 to 2.7G
            # sat in 37 arenas of 64M or more (#1681). Two arenas cap that,
            # and show whether the memory was only the allocator's. It can
            # go once Conary#699 reads the ledger forward instead.
            MALLOC_ARENA_MAX = "2";
          };
          serviceConfig = {
            User = ledger.flow.user;
            ExecStartPre = pkgs.writeShellScript "conary-flow-secret" ''
              umask 077
              # Trimmed at both ends, as burrow-events and the hooks read it.
              s=$(< "$CREDENTIALS_DIRECTORY/webhook")
              s=''${s#"''${s%%[![:space:]]*}"}
              s=''${s%"''${s##*[![:space:]]}"}
              printf %s "$s" > ${secret}
            '';
            ExecStart = "${ledger.package}/bin/conaryd";
            RuntimeDirectory = builtins.baseNameOf (builtins.dirOf socket);
            RuntimeDirectoryMode = "0700";
            # The repos' hooks' secret and the App's key, for its token.
            LoadCredential = autoland.flow.credentials;
            # A stop tells conaryd alone, and ends every worker still in
            # its cgroup when it has gone (the pipeline switch: no worker
            # outlives its service's stop). The switch writes the flow's
            # machine pause first, so a drained flow has none left; a
            # restart's lost workers are the flow's lost jobs, which it
            # counts and books again.
            KillMode = "mixed";
            # Fits inside the 120s pipeline full-stop bound (docs/CANON.md §2)
            # after the switch's bounded pause (15s) and worker drain (60s).
            TimeoutStopSec = "30s";
            Restart = "always";
            RestartSec = 1;
          };
        };
        # A repo given to conaryd gets its first pass from conaryd's
        # start, which kicks every repo it's given. One taken off is let go
        # of only once conaryd has started again without it: a pass reads
        # its repos before it takes the repo's lock, so until then one that
        # read the old file may still start. Then it says which publication
        # it started on, which burrow-landing waits for.
        conary-flow-given = {
          burrow.pipeline.layer = "train";
          description = "landing: restart conaryd's flow on the repos it's given";
          restartIfChanged = false;
          serviceConfig.Type = "oneshot";
          # The publication it started on, by its serial (written after the
          # file, so conaryd read that one or a later one); again while it
          # changed under it, since a change that comes while this runs may
          # start no run of its own.
          script = ''
            # The serial is `N SHA256`: the count, and the file it counts.
            count() { cut -d' ' -f1 < ${serial}; }
            while :; do
              on=$(count)
              ${pkgs.systemd}/bin/systemctl restart conary-flow.service
              printf %s "$on" > ${started}.pending
              chmod 0644 ${started}.pending
              mv ${started}.pending ${started}
              [ "$(count)" = "$on" ] && break
            done
          '';
        };
      };
      systemd.paths = {
        conary-flow-given = {
          burrow.pipeline.layer = "train";
          wantedBy = [ "multi-user.target" ];
          pathConfig.PathChanged = serial;
        };
      };
    })
  ]);
}
