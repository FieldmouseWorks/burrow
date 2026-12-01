# The proofs still evaluate. They aren't checks (flake.nix,
# legacyPackages.SYSTEM.proofs): a machine builds them, and the hosted gate
# can't. This check builds nothing of them. It only works out the agents
# proof's derivation path and writes it out, with its context discarded so
# that none of the proof's derivations is an input. It exists so that a change
# breaking the proof's expression fails the hosted gate, not first a
# machine's deploy. It runs no tests (testFiles), so the negative run doesn't
# count it as running the proof's.
#
# It also holds what one evaluation of the proof costs: the NixOS systems
# it evaluates (each test's host and the guests its sandboxes are built
# from) and the package sets they make. The hosts take the flake's pkgs and
# every guest the set they share (modules/agents.nix); a system whose
# nixpkgs module makes its own set (including via `mkForce`), or a guest with an
# overlay of its own, adds one. A host's nixpkgs.overlays says nothing here: runNixOSTest gives
# its nodes the flake's pkgs read-only (node.pkgsReadOnly), which refuses
# an overlay of the node's own and reports that set's (nixpkgs' own lib
# overlay) as the node's. A test that turns read-only off makes its host a
# set of its own. Out of this same evaluation, so the gate evaluates the
# proof once.
{ self, pkgs, system, ... }:
let
  inherit (pkgs) lib;
  proof = self.legacyPackages.${system}.proofs.agents;
  tests = lib.attrValues proof.entries;
  hosts = map (test: test.config.nodes.host) tests;
  guests = lib.concatMap (host: lib.attrValues host.burrow.agents.guests) hosts;
  ownSet = guest:
    guest.options.nixpkgs.pkgs.files != [ "burrow:agents-shared-guest-pkgs" ]
    || guest.config.nixpkgs.overlays != [ ];
  counted = {
    systems = lib.length hosts + lib.length guests;
    packageSets = 2
      + lib.count (test: !test.config.node.pkgsReadOnly) tests
      + lib.count ownSet guests;
  };
  expected = {
    systems = 26;
    packageSets = 2;
  };
in
pkgs.runCommand "proofs-evaluate" {
  agents = builtins.unsafeDiscardStringContext proof.drvPath;
  cost =
    if counted == expected then builtins.toJSON counted
    else throw ''
      checks/proofs-evaluate.nix: one evaluation of the agents proof now makes ${toString counted.systems} NixOS systems and ${toString counted.packageSets} package sets, where it made ${toString expected.systems} and ${toString expected.packageSets}.
      A new test, engine or guest module changed it. If the change needs it, set the numbers here and say why in the PR; otherwise let the guests share their package set (modules/agents.nix) and the test hosts carry only the engines their tests start.
    '';
  passthru.testFiles = [ ];
} ''
  printf '%s\n' "$agents" > $out
''
