# Role engine, model identifier and effort policy check (crates/burrow-house):
# rejects role engine overrides, hardcoded fallback engines, role model/effort
# rules, concrete model identifiers, and tracked Nix effort/model pins outside
# declared settings.
#
#   burrow.lib.rolePolicyCheck {
#     inherit pkgs;
#     src = ./.;               # repository root to scan
#     paths = [ "." ];         # relative paths under src (default: [ "." ])
#     testPaths = [ "tests" ]; # test fixture prefixes (default: [ "tests" ])
#   }
{ self }:
{
  pkgs,
  src,
  paths ? [ "." ],
  testPaths ? [ "tests" ],
  name ? "role-policy-check",
}:
let
  inherit (pkgs) lib;
  house = self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-house;
  scanFlags = lib.concatMapStringsSep " " (p: "--scan ${lib.escapeShellArg p}") paths;
  testFlags =
    if testPaths == [ ] then
      "--test-path ''"
    else
      lib.concatMapStringsSep " " (p: "--test-path ${lib.escapeShellArg p}") testPaths;
in
pkgs.runCommand name {
  # Static source scan over tracked Rust and Nix files; runs no tests.
  passthru.testFiles = [ ];
} ''
  ${lib.getExe' house "burrow-house"} role-policy ${scanFlags} ${testFlags} ${src}
  touch $out
''
