# house: every repo's copies of the house blocks (the files in house/, each
# between its markers in AGENTS.md) kept the same as burrow's, and its
# labels as burrow sets them (crates/burrow-house). A change to a block here
# reaches each repo as one PR, which conaryd's landing flow lands: the
# machine's own App's (burrow.github.machinery), when it has one. The labels
# are written straight to the repo, as that App too: its PRs already take
# Pull requests: write, which GitHub's label endpoints take as well (or
# Issues: write). Nothing waits for a timer: a switch that brings new blocks
# or labels starts a pass over every repo, and a push to a repo's default
# branch one over that repo.
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.house;
  inherit (config.burrow) user;
  inherit (lib) mkOption types;
  # The blocks the running system has: /etc moves to a switch's new ones
  # before it starts anything, so a pass started under older blocks can tell.
  current = "burrow/house";
  lockDir = "/run/house-sync";
  # A pass GitHub's rate limit held off books itself here for when it lifts
  # (burrow-events' wake file for the handler).
  stateDir = "${config.burrow.stateDir}/house-sync";
  wake = "${stateDir}/wake.json";

  # What a pass is told (crates/burrow-house), and the command with it built
  # in. gh is the machine's: as its own App, when it has one.
  syncConfig = pkgs.writeText "house-sync.json" (builtins.toJSON {
    house = ../house;
    current = "/etc/${current}";
    lock = "${lockDir}/lock";
    inherit wake;
    inherit (cfg) owners exclude dryRun labels retiredLabels;
    notify = "${config.burrow.tools.notify}/bin/${config.burrow.prefix}-notify";
  });
  sync = pkgs.runCommand "house-sync" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "house-sync";
  } ''
    makeBinaryWrapper ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-house}/bin/house-sync \
      $out/bin/house-sync --add-flags ${syncConfig} \
      --prefix PATH : ${lib.makeBinPath [ config.burrow.github.machineGh ]}
  '';
in
{
  imports = [
    (import ./common.nix inputs)
    { key = "burrow/notify"; imports = [ (import ./notify.nix inputs) ]; }
    { key = "burrow/events"; imports = [ (import ./events.nix inputs) ]; }
    { key = "burrow/github"; imports = [ (import ./github.nix inputs) ]; }
  ];

  options.burrow.house = {
    enable = lib.mkEnableOption "house-sync, every repo's house blocks kept current";

    owners = mkOption {
      type = types.listOf types.str;
      default = config.burrow.autoland.owners or [ ];
      defaultText = lib.literalExpression "config.burrow.autoland.owners";
      description = "GitHub users and orgs whose repos it keeps (every non-archived, non-fork repo).";
    };

    exclude = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = ''
        Repos to leave alone, as OWNER/NAME, each side a name or a glob of one
        with `*` and `?`, in any case (crates/burrow-house/src/sync/exclude.rs). Not
        autoland's exclude: a repo that lands its own PRs still keeps the
        house blocks, and gets its house PR to land its own way.
      '';
    };

    dryRun = mkOption {
      type = types.bool;
      default = false;
      description = "Only log what a pass would do (`house-sync status`), changing nothing on GitHub.";
    };

    labels = mkOption {
      type = types.listOf (import ../lib/github-label.nix { inherit lib; }).label;
      default = lib.optionals (config.burrow.autoland.enable or false) config.burrow.autoland.labels.managed;
      defaultText = lib.literalMD "`burrow.autoland.labels.managed` when autoland is on, else none";
      description = ''
        The labels every repo it keeps has as burrow sets them: one that's
        missing is made, and one whose colour or description has drifted is
        put back. Every other label is the repo's own and left as it is.
      '';
    };

    retiredLabels = mkOption {
      type = types.listOf (types.strMatching "[^,]+");
      default = [ ];
      example = [ "waiting: reviewer" ];
      description = ''
        Labels burrow no longer uses, deleted from each repo it keeps once no
        open issue or PR there carries one; one still on something is left
        for a later pass.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = let
      names = map lib.toLower (map (l: l.name) cfg.labels);
      twice = lib.unique (lib.filter (n: lib.count (m: m == n) names > 1) names);
      both = lib.filter (n: lib.elem (lib.toLower n) names) cfg.retiredLabels;
    in [
      {
        assertion = twice == [ ];
        message = "burrow.house.labels names these more than once (GitHub's label names ignore case): ${lib.concatStringsSep ", " twice}";
      }
      {
        assertion = both == [ ];
        message = "burrow.house.retiredLabels names labels burrow.house.labels keeps: ${lib.concatStringsSep ", " both}";
      }
    ];
    burrow.notify.enable = true;
    environment.systemPackages = [ sync ];
    environment.etc.${current}.source = ../house;
    # Every pass, full or one repo's, takes this lock: burrow-events lines
    # them up, but not across its own restarts, and two passes at once can
    # each close the other's PR.
    systemd.tmpfiles.rules = map (d: "d ${d} 0755 ${user} ${config.users.users.${user}.group} -") [ lockDir stateDir ];

    # A push to a repo's default branch (a house PR merged, AGENTS.md edited
    # by hand, a new repo's first commits) starts house-sync@OWNER-REPO, its
    # pass over that repo. burrow-events' catch-up, when it starts and hourly,
    # is the full pass, for what no push reports: a house PR closed unmerged.
    # New blocks or labels need nothing of their own: the units carry them
    # (sync's config), so a switch that brings some changes the units, and
    # burrow-events' switch kick for a handler whose units changed starts the
    # full pass.
    burrow.events.handlers.house = {
      events = [ "push" ];
      unit = "house-sync";
      pushes = "default";
      inherit wake;
    };
    systemd.services = lib.genAttrs [ "house-sync" "house-sync@" ] (name: {
      burrow.pipeline.layer = "jobs";
      description = "house-sync: ${if name == "house-sync" then "every repo's" else "%I's"} house blocks, as burrow has them";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = {
        Type = "oneshot";
        User = user;
        ExecStart = "${sync}/bin/house-sync${lib.optionalString (name == "house-sync@") " %I"}";
        TimeoutStartSec = "20min";
        Nice = 10;
      };
    });

    burrow.claude.referenceMd = lib.mkOrder 1060 ''
      ## The house blocks

      The house blocks in every repo's AGENTS.md (the house rules, the Pull
      requests section, and the shared review rules) are copies of the files in
      burrow's house/, and
      `house-sync` (on new blocks, and each repo's pushes to its default
      branch) opens a PR wherever a copy differs. To change one, change it in
      burrow, never between a repo's markers. It keeps the pipeline's labels'
      colours and descriptions the same way (burrow.house.labels), so change
      those in the machine's flake, not in a repo's label list.
    '';
  };
}
