# Checks that an App's `bot` account derives from `slug` and `accountId`
# once, `burrow.ledger.reviewers` defaults to `machineApp.bot` when configured,
# and `burrow.ledger` still refuses configs with neither `reviewers` nor
# `machinery`.
{
  self,
  pkgs,
  nixpkgs,
  cnStandIn,
  ...
}:
let
  inherit (nixpkgs) lib;
  eval =
    extra:
    (lib.nixosSystem {
      modules = [
        self.nixosModules.github
        self.nixosModules.ledger
        ../examples/machine.nix
        {
          burrow.ledger = {
            enable = true;
            package = cnStandIn;
            owners = [ "sam" ];
            anchorRepo = "sam/homelab";
          };
        }
        extra
      ];
    }).config;

  failedAssertions = c: map (a: a.message) (builtins.filter (a: !a.assertion) c.assertions);

  withMachinery = eval {
    burrow.github = {
      apps.workers = {
        id = 7;
        accountId = 8;
        slug = "sam-workers";
        keyFile = "/run/keys/workers.pem";
      };
      machinery = "workers";
    };
  };

  withoutReviewers = eval { };
  withoutReviewersFailures = failedAssertions withoutReviewers;

  checks = {
    "apps.<name>.bot derives login and id from slug and accountId" =
      withMachinery.burrow.github.apps.workers.bot == {
        login = "sam-workers[bot]";
        id = 8;
      };
    "burrow.ledger.reviewers defaults to machineApp.bot and formats CONARY_REVIEWERS" =
      withMachinery.burrow.ledger.env.CONARY_REVIEWERS == "sam-workers[bot]:8"
      && failedAssertions withMachinery == [ ];
    "burrow.ledger still fails closed with neither machinery nor reviewers" =
      builtins.any (lib.hasInfix "burrow.ledger.reviewers") withoutReviewersFailures;
  };
  failed = lib.attrNames (lib.filterAttrs (_: ok: !ok) checks);
in
if failed != [ ] then
  throw "ledger-bot-identity: ${lib.concatStringsSep "; " failed}"
else
  pkgs.writeText "ledger-bot-identity" (lib.concatStringsSep "\n" (lib.attrNames checks) + "\n")
