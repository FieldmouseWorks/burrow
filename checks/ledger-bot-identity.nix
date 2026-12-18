# Checks that an App's `bot` account derives from `slug` and `accountId`
# once, `burrow.ledger` defaults to stewardless configuration (empty
# reviewers, reviewAuthors, ownContexts, and reviewAdapter = "conary"),
# accepts `conary/train` without reviewers, rejects blank `ownContexts`, and
# fails closed when steward-gated `ownContexts` are set without `reviewers`.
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

  withSteward = eval (
    { config, ... }:
    {
      burrow.github = {
        apps.workers = {
          id = 7;
          accountId = 8;
          slug = "sam-workers";
          keyFile = "/run/keys/workers.pem";
        };
        machinery = "workers";
      };
      burrow.ledger = {
        ownContexts = [ "review-settled" ];
        reviewers = [ config.burrow.github.machineApp.bot ];
      };
    }
  );

  stewardWithoutReviewers = eval {
    burrow.ledger.ownContexts = [ "review-settled" ];
  };

  trainOnly = eval {
    burrow.ledger.ownContexts = [ "conary/train" ];
  };

  blankOwnContext = eval {
    burrow.ledger.ownContexts = [ " " ];
  };

  hasDefaultStewardlessEnv =
    c:
    c.burrow.ledger.env.CONARY_REVIEWERS == ""
    && c.burrow.ledger.env.CONARY_REVIEW_AUTHORS == ""
    && c.burrow.ledger.env.CONARY_REVIEW_ADAPTER == "conary"
    && c.burrow.ledger.env.CONARY_OWN_CONTEXTS == "";

  checks = {
    "apps.<name>.bot derives login and id from slug and accountId" =
      withMachinery.burrow.github.apps.workers.bot == {
        login = "sam-workers[bot]";
        id = 8;
      };
    "default stewardless config succeeds without reviewers (with or without machinery)" =
      hasDefaultStewardlessEnv withMachinery
      && failedAssertions withMachinery == [ ]
      && hasDefaultStewardlessEnv withoutReviewers
      && failedAssertions withoutReviewers == [ ];
    "explicit steward-gated config accepts machineApp.bot and sets CONARY_REVIEWERS" =
      withSteward.burrow.ledger.env.CONARY_REVIEWERS == "sam-workers[bot]:8"
      && withSteward.burrow.ledger.env.CONARY_OWN_CONTEXTS == "review-settled"
      && failedAssertions withSteward == [ ];
    "steward-gated ownContexts without reviewers fails closed" =
      builtins.any (lib.hasInfix "burrow.ledger.reviewers") (failedAssertions stewardWithoutReviewers);
    "conary/train alone does not require reviewers" = failedAssertions trainOnly == [ ];
    "blank ownContexts entry fails closed" = builtins.any (lib.hasInfix "burrow.ledger.ownContexts") (
      failedAssertions blankOwnContext
    );
  };
  failed = lib.attrNames (lib.filterAttrs (_: ok: !ok) checks);
in
if failed != [ ] then
  throw "ledger-bot-identity: ${lib.concatStringsSep "; " failed}"
else
  pkgs.writeText "ledger-bot-identity" (lib.concatStringsSep "\n" (lib.attrNames checks) + "\n")
