# Each flaky the machine runs asks GitHub through the first gh on its
# caller's PATH (the machine's, which knows an App's env), with no gh
# of its own ahead of it: the toolbox's `flaky` CLI.
{ self, pkgs, ... }:
let
  example = self.nixosConfigurations.example.config;
  # GitHub's answer to gh api -i for an empty quarantine, and a note
  # that it was asked.
  gh = pkgs.writeShellScript "gh" ''
    echo "$*" >>"$CALLED"
    printf 'HTTP/2.0 200 OK\nContent-Type: application/json\r\n\r\n[]'
  '';
in pkgs.runCommand "flaky-gh-check" { } ''
  mkdir bin && ln -s ${gh} bin/gh
  flaky="${example.system.path}/bin/flaky quarantine sam/r"
  said=$(env -i PATH=$PWD/bin CALLED=$PWD/called $flaky 2>&1) || { echo "$flaky: $said"; exit 1; }
  grep -q '^api .*repos/sam/r/issues?labels=${example.burrow.autoland.flaky.label}' called || { echo "$flaky asked GitHub through a gh of its own: $said"; exit 1; }
  touch $out
''
