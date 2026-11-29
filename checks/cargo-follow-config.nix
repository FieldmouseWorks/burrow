# The example's cargo-follow reads the config its module writes (a field the
# binary doesn't know fails it), and says the manifests it keeps — including
# `first` for repos in burrow.autoland.pipelineRepos / leadRepos and none for
# non-pipeline repos or when autoland is off. And the config names every
# label a PR on its way carries, so a pass leaves that PR's head alone.
{ self, pkgs, ... }:
let
  followOf = machine: pkgs.lib.getExe (builtins.head (builtins.filter (p: (p.name or "") == "cargo-follow")
    machine.config.environment.systemPackages));
  example = followOf self.nixosConfigurations.example;
  pipeline = followOf (self.nixosConfigurations.example.extendModules {
    modules = [
      {
        burrow.autoland = {
          pipelineRepos = [ "Sam/Homelab" ];
          leadRepos = [ "sam/burrow" ];
          labels.first = "urgent";
        };
        burrow.updates.follow.manifests = [
          { repo = "sam/burrow"; path = "crates/Cargo.toml"; }
          { repo = "sam/other"; path = "Cargo.toml"; }
        ];
      }
    ];
  });
  noAutoland = followOf (self.nixosConfigurations.example.extendModules {
    modules = [
      {
        burrow.autoland = {
          enable = pkgs.lib.mkForce false;
          pipelineRepos = [ "sam/homelab" ];
        };
      }
    ];
  });
  # The config file a wrapper passes its cargo-follow.
  written = wrapper: ''"$(grep -a -o -m1 '/nix/store/[a-z0-9]*-cargo-follow\.json' ${wrapper})"'';
in pkgs.runCommand "cargo-follow-config-check" { nativeBuildInputs = [ pkgs.jq ]; } ''
  jq -e '.frozen == ["waiting: review", "waiting: CI", "waiting: proof slot", "waiting: machine checks", "waiting: train", "waiting: merge"]' \
    ${written example} >/dev/null || { echo "example keeps: $(jq -c .frozen ${written example})"; exit 1; }
  jq -e '.frozen == []' ${written noAutoland} >/dev/null \
    || { echo "noAutoland keeps: $(jq -c .frozen ${written noAutoland})"; exit 1; }

  got=$(${example} config)
  [ "$got" = "sam/homelab:tools/Cargo.toml" ] || { echo "example got: $got"; exit 1; }

  got=$(${pipeline} config)
  expected=$(printf '%s\n' \
    "sam/homelab:tools/Cargo.toml [urgent]" \
    "sam/burrow:crates/Cargo.toml [urgent]" \
    "sam/other:Cargo.toml")
  [ "$got" = "$expected" ] || { echo "pipeline got:"; echo "$got"; echo "expected:"; echo "$expected"; exit 1; }

  got=$(${noAutoland} config)
  [ "$got" = "sam/homelab:tools/Cargo.toml" ] || { echo "noAutoland got: $got"; exit 1; }

  touch $out
''
