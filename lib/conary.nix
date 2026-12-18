# The one Conary: the rev every conary-* crate in crates/Cargo.lock comes
# from. burrow's crates link it, and the ledger's package (burrow.ledger
# .package) comes from the locked `conary` flake input held to that rev, so
# both agree on the ledger contract. Moving Conary means bumping
# crates/Cargo.lock and flake.nix/flake.lock together.
{ lib, conary }:
let
  lock = builtins.fromTOML (builtins.readFile ../crates/Cargo.lock);
  sources = lib.unique (
    map (p: p.source) (builtins.filter (p: lib.hasPrefix "conary-" p.name && p ? source) lock.package)
  );
  # git+URL?rev=REV#REV
  parsed = builtins.match "git\\+([^?#]+)(\\?[^#]*)?#([0-9a-f]{40})" (builtins.head sources);
in
if builtins.length sources != 1 then
  throw "crates/Cargo.lock takes Conary from ${toString (builtins.length sources)} sources (${lib.concatStringsSep ", " sources}): pin every conary-* crate at one rev"
else if parsed == null then
  throw "crates/Cargo.lock takes Conary from ${builtins.head sources}, not a git rev"
else if (conary.rev or null) != builtins.elemAt parsed 2 then
  throw "flake.lock pins conary at ${conary.rev or "<unknown>"}, but crates/Cargo.lock links conary-* at ${builtins.elemAt parsed 2}: update both together"
else
  {
    url = builtins.elemAt parsed 0;
    rev = builtins.elemAt parsed 2;
    src = conary;
    flake = _: conary;
  }
