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
  inherit (cfg.reviewer.app) slug accountId;
  login = if slug == null then null else "${slug}[bot]";
  # The Apps the reviewer's must not be, by their bots' ids.
  others = [ cfg.app.accountId ]
    ++ lib.optional (machineApp != null) machineApp.accountId
    ++ lib.optional (renovate != null) renovate.accountId;
  lower = map lib.toLower;
in
{
  # The App by its slug, a label, and its bot's numeric id, which is what
  # the flow matches.
  options.burrow.autoland.reviewer.account = mkOption {
    type = types.nullOr types.attrs;
    readOnly = true;
    internal = true;
    default = if slug == null || accountId == null then null else { inherit login; id = accountId; };
    description = "The reviewer App's bot as the flow's settings name it: `{ login, id }`, or null without one.";
  };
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
    accountId = mkOption {
      type = types.nullOr types.ints.positive;
      default = null;
      example = 123458;
      description = ''
        The numeric user id of the App's bot (SLUG[bot]), which is what the
        flow matches its posts by, distinct from the App's id. Needed with
        `slug`.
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
        assertion = (slug == null) == (accountId == null);
        message = "burrow.autoland.reviewer.app: slug and accountId go together, the App's bot by its login and the numeric id the flow matches it by.";
      }
      {
        # One the steward, a fix job or Renovate posts as could pass its
        # own work as reviewed.
        assertion = login == null || !(lib.elem login ([ "${cfg.app.slug}[bot]" ]
          ++ lib.optional (machineApp != null) "${machineApp.slug}[bot]"
          ++ lib.optional (renovate != null) renovate.login)) && !(lib.elem accountId others);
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
        assertion = accountId == null || ledger.reviewAdapter == "conary" || !(lib.elem accountId (map (a: a.id) ledger.reviewAuthors));
        message = "burrow.ledger.reviewAuthors has the machine's own reviewer, and burrow.ledger.reviewAdapter is Codex's, which can't read its posts.";
      }
    ];
  };
}
