# Each flaky the machine runs asks GitHub through the first gh on its
# caller's PATH (the machine's, which knows an App's env), with no gh
# of its own ahead of it: the toolbox's, and burrow-upkeep's `watch`,
# which runs it as a library, reading the config the module writes (a
# field it doesn't know fails it): the one Conary's token command names.
{ self, pkgs, nixpkgs, ... }:
let
  example = self.nixosConfigurations.example.config;
  # burrow-upkeep and its config, as `BIN CONFIG token --bare`.
  upkeep = nixpkgs.lib.take 2 (nixpkgs.lib.splitString " " example.burrow.autoland.flow.token);
  # GitHub's answer to gh api -i for an empty quarantine, and a note
  # that it was asked.
  gh = pkgs.writeShellScript "gh" ''
    echo "$*" >>"$CALLED"
    printf 'HTTP/2.0 200 OK\nContent-Type: application/json\r\n\r\n[]'
  '';
in pkgs.runCommand "flaky-gh-check" { nativeBuildInputs = [ pkgs.jq ]; } ''
  mkdir bin && ln -s ${gh} bin/gh
  [ "$(jq -r '.flaky' ${builtins.elemAt upkeep 1})" != null ] || { echo "burrow-upkeep's config has no flaky tests"; exit 1; }
  for flaky in "${example.system.path}/bin/flaky quarantine sam/r" "${builtins.concatStringsSep " " upkeep} watch sam/r --now 1800000000"; do
    rm -f called
    said=$(env -i PATH=$PWD/bin CALLED=$PWD/called $flaky 2>&1) || { echo "$flaky: $said"; exit 1; }
    grep -q '^api .*repos/sam/r/issues?labels=flaky' called || { echo "$flaky asked GitHub through a gh of its own: $said"; exit 1; }
  done
  touch $out
''
