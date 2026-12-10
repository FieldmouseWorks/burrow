# Authorized door authors are declared once (burrow.authors in
# modules/common.nix) and every issue door reads config.burrow.authors
# (crates/burrow-house authors-once). Only Nix files under modules/ are inputs,
# so unrelated doc or Rust changes don't rebuild this check.
{ self, pkgs, ... }:
let
  inherit (pkgs) lib;
  house = self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-house;
  sources = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.fileFilter (f: f.hasExt "nix") ../modules;
  };
in
pkgs.runCommand "authors-once-check" {
  # Static source scan over tracked Nix module files; runs no tests.
  passthru.testFiles = [ ];
} ''
  ${lib.getExe' house "burrow-house"} authors-once --scan modules ${sources}
  touch $out
''
