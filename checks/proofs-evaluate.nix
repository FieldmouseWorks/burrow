# The proofs still evaluate. They aren't checks (flake.nix,
# legacyPackages.SYSTEM.proofs): a machine builds them, and the hosted gate
# can't. This check builds nothing of them. It only works out the agents
# proof's derivation path and writes it out, with its context discarded so
# that none of the proof's derivations is an input. It exists so that a change
# breaking the proof's expression fails the hosted gate, not first a
# machine's deploy. It runs no tests (testFiles), so the negative run doesn't
# count it as running the proof's.
{ self, pkgs, system, ... }:
pkgs.runCommand "proofs-evaluate" {
  agents = builtins.unsafeDiscardStringContext self.legacyPackages.${system}.proofs.agents.drvPath;
  passthru.testFiles = [ ];
} ''
  printf '%s\n' "$agents" > $out
''
