{
  description = "PROJECT";

  # Tracks burrow's main; `flake.lock` holds the pinned commit (`nix flake
  # update burrow`).
  inputs.burrow.url = "git+https://github.com/FieldmouseWorks/burrow?shallow=1";

  # `nix develop` for the toolchains, `nix flake check` for the gate. Keep
  # only the languages this repo has (see burrow's lib/project.nix).
  outputs =
    { self, burrow }:
    burrow.lib.project {
      inherit self;
      rust = { };
      python = { };
    };
}
