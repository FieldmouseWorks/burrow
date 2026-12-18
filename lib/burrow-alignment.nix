# Hermetic check holding a flake's pinned burrow revision, workflow @sha refs,
# and AGENTS.md house:* blocks in agreement.
pkgs: self:
pkgs.runCommand "burrow-alignment"
  {
    nativeBuildInputs = [ pkgs.python3 ];
    passthru.testFiles = [ ];
  }
  ''
    python3 ${./burrow-alignment.py} ${self} ${../house}
    touch $out
  ''
