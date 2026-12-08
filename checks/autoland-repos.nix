# A repo's settings in burrow.autoland.repos: each one the steward
# reads is taken, and one it doesn't (a typo, or one from a newer
# burrow) is refused rather than doing nothing. As update-origin
# does, it reads only autoland.nix's assertions.
{ self, pkgs, nixpkgs, ... }:
let
  lib = nixpkgs.lib;
  assertionsFor = repo: rc: let
    machine = self.nixosConfigurations.example.extendModules {
      modules = [{ burrow.autoland.repos.${repo} = rc; }];
    };
    mine = lib.filter (d: lib.hasSuffix "/modules/autoland.nix" (toString d.file)) machine.options.assertions.definitionsWithLocations;
  in lib.concatMap (d: d.value) mine;
  refused = repo: rc: lib.any (a: !a.assertion && lib.hasPrefix "burrow.autoland.repos: no such setting:" a.message
    && lib.hasInfix "\"${repo}\"." a.message) (assertionsFor repo rc);
  badTimeout = value: lib.any (a: !a.assertion &&
    a.message == "burrow.autoland.repos: proofTimeoutMinutes must be a positive integer.")
    (assertionsFor "sam/timeout" { proofTimeoutMinutes = value; });
  badTools = value: lib.any (a: !a.assertion &&
    a.message == "burrow.autoland.repos: proofToolsRef must name a branch under refs/heads/.")
    (assertionsFor "sam/tools" { proofToolsRef = value; });
  badDisputedP2 = value: lib.any (a: !a.assertion &&
    a.message == ''burrow.autoland.repos: disputedP2 must be "block" or "judge".'')
    (assertionsFor "sam/disputed" { disputedP2 = value; });
  # A proof runs on a PR's head, the train's checks on its candidates, so a
  # repo can have both: none of autoland.nix's assertions about a repo's
  # proofs refuses one with its train on.
  trainProofs = lib.filter (a: !a.assertion && lib.hasInfix "proof" a.message)
    (assertionsFor "sam/train" {
      train = true;
      proofBuilds.agents = "legacyPackages.x86_64-linux.proofs.agents";
      proofRuns.gate = "make check";
      proofJobs.hil = "Run the bench.";
    });
  every = {
    rounds = 3; disputedP2 = "judge"; handoffAfter = 30; sessionHandoffAfter = 30; settleDelay = 5;
    stallAfter = 60; holdStallAfter = 60; renovateMergeAfter = 60; directPush = false; ruleset = true;
    requireCi = false; proofJobs.hil = "Run the bench."; proofBuilds.vm = "checks.x86_64-linux.vm";
    proofToolsRef = "refs/heads/main"; proofTimeoutMinutes = 720; proofRuns.gate = "make check"; proofSlots = 1; keepBranches = [ "keep/*" ]; review = "connector";
    train = false; trainSize = 8; trainRequire = [ ]; trainStallAfter = 60;
  };
  wrong = lib.filter (k: refused "sam/one" { ${k} = every.${k}; }) (lib.attrNames every)
    ++ map (k: "${k}, which is no setting") (lib.filter (k: !(refused "sam/typo" { ${k} = { }; }))
      # oneWay moved to Conary's class policy (burrow.ledger.policy), and
      # codex to review (autoland/reviewer.nix).
      [ "proofRun" "keepBranch" "Rounds" "proofjobs" "slots" "oneWay" "codex" ])
    ++ lib.optional (lib.any (value: !(badTimeout value)) [ 0 (-1) "720" 1.5 null ]) "invalid proof timeout accepted"
    ++ lib.optional (lib.any (value: !(badTools value)) [ "main" "refs/pull/5/head" "refs/heads/" 1 false ]) "invalid tools ref accepted"
    ++ lib.optional (badTools null || badTools "refs/heads/main") "valid tools ref refused"
    ++ lib.optional (badTimeout 720) "valid proof timeout refused"
    ++ lib.optional (lib.any (value: !(badDisputedP2 value)) [ "ignore" 1 null false ]) "invalid disputedP2 accepted"
    ++ lib.optional (badDisputedP2 "block" || badDisputedP2 "judge") "valid disputedP2 refused"
    ++ lib.optional (trainProofs != [ ]) "a repo with its train on and proofs, refused";
in pkgs.runCommand "autoland-repos-check" { } ''
  ${lib.concatMapStrings (w: "echo 'wrong for ${w}'
") wrong}
  [ ${toString (builtins.length wrong)} = 0 ]
  touch $out
''
