# The machine's own reviewer (crates/burrow-reviewer, burrow#1602 W2-F): the
# account it posts as, and what keeps a repo it reviews (a repo's `review`
# set to "machine") apart from the connector's. The flow config each such
# repo is rendered with is autoland/shadow.nix's.
_inputs:
{ config, lib, ... }:
let
  inherit (lib) mkOption types;
  cfg = config.burrow.autoland;
  ledger = config.burrow.ledger;
  inherit (config.burrow.github) machineApp;
  renovate = config.burrow.updates.renovate.actor;
  # The repos it reviews, by the name `repos` spells them with.
  machine = lib.attrNames (lib.filterAttrs (_: rc: (rc.review or null) == "machine") cfg.repos);
  slug = cfg.reviewer.app.slug;
  login = if slug == null then null else "${slug}[bot]";
  lower = map lib.toLower;
in
{
  # The App by its slug alone, as the flow's settings match it; its id goes
  # beside it once Conary matches reviewers by id (Conary#656).
  options.burrow.autoland.reviewer.app = {
    slug = mkOption {
      type = types.nullOr (types.strMatching "[a-z0-9][a-z0-9-]*");
      default = null;
      example = "sams-reviewer";
      description = ''
        The slug of the GitHub App the machine's own reviewer posts as:
        its reviews and summary comments are SLUG[bot]'s, and in a repo
        whose `review` is "machine" the flow reads only that account's
        posts as the reviewer's word. An App of its own, never the
        steward's, the machinery's or Renovate's, so no other job on the
        machine can post as the reviewer. Null: no repo can be reviewed by
        it.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = lib.all (r: lib.elem (cfg.repos.${r}.review or "connector") [ "connector" "machine" "none" ]) (lib.attrNames cfg.repos);
        message = "burrow.autoland.repos: a repo's review is \"connector\", \"machine\" or \"none\".";
      }
      {
        assertion = machine == [ ] || login != null;
        message = "burrow.autoland.repos: ${lib.concatStringsSep ", " machine} ${if lib.length machine == 1 then "is" else "are"} reviewed by the machine's own reviewer, and burrow.autoland.reviewer.app.slug names no App for it to post as.";
      }
      {
        # One the steward, a fix job or Renovate posts as could pass its
        # own work as reviewed.
        assertion = login == null || !(lib.elem login ([ "${cfg.app.slug}[bot]" ]
          ++ lib.optional (machineApp != null) "${machineApp.slug}[bot]"
          ++ lib.optional (renovate != null) renovate.login));
        message = "burrow.autoland.reviewer.app.slug is the steward's, the machinery's or Renovate's App: the reviewer needs an App no other job on the machine posts as.";
      }
      {
        # The owner's door asks Codex's connector, as the owner, for a
        # review the flow there doesn't read.
        assertion = lib.intersectLists (lower machine) (lower cfg.askAsOwner.repos) == [ ];
        message = "burrow.autoland.askAsOwner.repos has a repo whose review is \"machine\": the owner's door asks Codex's connector there, whose review the flow doesn't read.";
      }
      {
        # The ledger's own sync reads every repo with one adapter
        # (burrow.ledger.reviewAdapter): Codex's would misread the
        # reviewer's posts. A repo it reviews has them recorded by the flow,
        # with that repo's own adapter.
        assertion = login == null || ledger.reviewAdapter == "conary" || !(lib.elem login ledger.reviewAuthors);
        message = "burrow.ledger.reviewAuthors has the machine's own reviewer, and burrow.ledger.reviewAdapter is Codex's, which can't read its posts.";
      }
    ];
  };
}
