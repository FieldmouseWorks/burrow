# No role's engine, model identifier or effort policy is pinned outside
# declared settings (crates/burrow-house role-policy). Only Rust files under
# crates/ and Nix files under modules/ are inputs, so unrelated doc or
# workflow changes don't rebuild this check.
{ self, pkgs, ... }:
let
  inherit (pkgs) lib;
  sources = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      (lib.fileset.fileFilter (f: f.hasExt "rs") ../crates)
      (lib.fileset.fileFilter (f: f.hasExt "nix") ../modules)
    ];
  };
in
self.lib.rolePolicyCheck {
  inherit pkgs;
  src = sources;
  paths = [ "crates" "modules" ];
}
