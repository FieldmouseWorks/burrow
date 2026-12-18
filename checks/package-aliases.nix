# A folded crate's old package (flake.nix's folded) is the crate it
# folded into, run as the program it was: the same derivation, that
# program its mainProgram, a program the crate builds (its own
# src/bin/NAME.rs or src/bin/NAME/main.rs), and no crate's own package
# shadowed by it. So `nix run .#NAME` from a machine's flake or a
# recovery note runs what it did.
{
  self,
  pkgs,
  nixpkgs,
  system,
  crates,
  folded,
  ...
}:
let
  inherit (nixpkgs) lib;
  p = self.packages.${system};
  wrong = lib.concatLists (
    lib.mapAttrsToList (
      crate: programs:
      lib.concatMap (
        program:
        let
          bin = ../crates + "/${crate}/src/bin";
        in
        lib.optional (crates.packages.${system} ? ${program}) "${program} is a crate's own package"
        ++ lib.optional (p.${program}.drvPath != p.${crate}.drvPath) "${program} isn't ${crate}'s package"
        ++ lib.optional (
          lib.getExe p.${program} != "${p.${crate}}/bin/${program}"
        ) "${program} runs ${lib.getExe p.${program}}"
        ++ lib.optional (
          !(builtins.pathExists (bin + "/${program}.rs") || builtins.pathExists (bin + "/${program}/main.rs"))
        ) "${crate} builds no ${program}"
      ) programs
    ) folded
  );
in
assert lib.assertMsg (wrong == [ ]) "package aliases: ${lib.concatStringsSep "; " wrong}";
pkgs.writeText "package-aliases" (
  lib.concatStrings (lib.mapAttrsToList (crate: programs: "${crate}: ${toString programs}\n") folded)
)
