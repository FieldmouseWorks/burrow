{
  description = "burrow: reusable NixOS modules for an agent-operated machine";

  # Inputs are git+https rather than github: so they also fetch from sandboxes
  # that only allow plain git reads of GitHub.
  inputs = {
    nixpkgs.url = "git+https://github.com/NixOS/nixpkgs?ref=nixos-26.05&shallow=1";
    # sccache 0.19 (client-side mode in modules/rust-cache.nix) tracks unstable.
    nixpkgs-unstable.url = "git+https://github.com/NixOS/nixpkgs?ref=nixos-unstable&shallow=1";
    rust-overlay = {
      url = "git+https://github.com/oxalica/rust-overlay?shallow=1";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "git+https://github.com/ipetkov/crane?shallow=1";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      crane,
      ...
    }@inputs:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      rustPkgs = import nixpkgs {
        inherit system;
        overlays = [ (import rust-overlay) ];
      };
      craneLib = (crane.mkLib rustPkgs).overrideToolchain (
        p: p.rust-bin.fromRustupToolchainFile ./crates/rust-toolchain.toml
      );
      lib = nixpkgs.lib;

      # Each module gets burrow's own inputs, a key, so importing one twice
      # (say, on its own and via default) is harmless, and its file, so what it
      # defines says where it came from rather than nixpkgs' flake.nix.
      applied = lib.genAttrs names (name: import ./modules/${name}.nix inputs);
      module = name: {
        _file = toString ./modules/${name}.nix;
        key = "burrow/${name}";
        imports = [ applied.${name} ];
      };
      names = [
        "health"
        "undo"
        "switch"
        "notify"
        "robot"
        "ops"
        "toolbox"
        "browser"
        "heartbeat"
        "backup"
        "github"
        "rust-cache"
        "cpu"
      ];
      # Each module evaluated on its own (standalone-NAME), and what keeps
      # a machine runnable (the example's held to it too).
      standalone = import ./tests/standalone-checks.nix {
        inherit
          self
          nixpkgs
          pkgs
          names
          ;
      };
      # Aliases for binaries bundled inside a crate package
      # (checks/package-aliases.nix holds each to its program).
      folded = {
        burrow-switch = [ "burrow-boot" ];
        burrow-health = [
          "burrow-heartbeat"
          "burrow-notify"
        ];
        burrow-ops = [ "burrow-robot" ];
      };

      # burrow's own Rust programs (crates/): one workspace built via crane.
      cargoToml = builtins.fromTOML (builtins.readFile ./crates/Cargo.toml);
      crateNames = cargoToml.workspace.members;
      extraFiles = [
        ".cargo"
        "docs/CANON.md"
        "house"
      ];
      src = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions (
          [ ./crates ]
          ++ map (p: ./. + "/${p}") (builtins.filter (p: builtins.pathExists (./. + "/${p}")) extraFiles)
        );
      };
      # Build root relative to source root (crane expects Cargo.toml at root).
      cratesSrc = craneLib.cleanCargoSource ./crates;
      fullSrc = src;
      commonArgs = {
        src = cratesSrc;
        strictDeps = true;
        nativeBuildInputs = [ pkgs.pkg-config ];
        buildInputs = [ pkgs.openssl ];
      };
      cargoArtifacts = craneLib.buildDepsOnly (
        commonArgs
        // {
          pname = "burrow-deps";
          version = "0.0.0";
        }
      );
      cargoVendorDir = craneLib.vendorCargoDeps { src = cratesSrc; };
      cratePackages = lib.genAttrs crateNames (
        crate:
        craneLib.buildPackage (
          commonArgs
          // {
            inherit cargoArtifacts;
            pname = crate;
            version = "0.0.0";
            cargoExtraArgs = "-p ${crate}";
            doCheck = false;
            meta.mainProgram = crate;
          }
        )
      );
      aliasPackages = lib.concatMapAttrs (
        crate: programs:
        lib.genAttrs programs (
          program:
          cratePackages.${crate}
          // {
            meta = (cratePackages.${crate}.meta or { }) // {
              mainProgram = program;
            };
          }
        )
      ) folded;
      cratesChecks = {
        rust-fmt = craneLib.cargoFmt {
          src = ./crates;
          pname = "burrow-fmt";
          version = "0.0.0";
        };
        rust-clippy = craneLib.cargoClippy (
          commonArgs
          // {
            inherit cargoArtifacts;
            pname = "burrow-clippy";
            version = "0.0.0";
            cargoClippyExtraArgs = "--workspace --all-targets --locked -- -D warnings";
          }
        );
        rust-test = craneLib.cargoTest (
          commonArgs
          // {
            inherit cargoArtifacts cargoVendorDir;
            src = fullSrc;
            sourceRoot = "source/crates";
            pname = "burrow-test";
            version = "0.0.0";
            cargoTestExtraArgs = "--workspace --locked";
            nativeCheckInputs = [
              pkgs.git
              pkgs.gh
              pkgs.jq
              pkgs.nixVersions.latest
              pkgs.util-linux
              pkgs.openssl
              pkgs.curl
              pkgs.python3
            ];
          }
        );
      };
    in
    {
      nixosModules = lib.genAttrs names module // {
        default = {
          key = "burrow/default";
          imports = map module names;
        };
      };

      packages.${system} = cratePackages // aliasPackages;

      # A bare machine with every module on, for the checks and as an example.
      nixosConfigurations.example = lib.nixosSystem {
        modules = [
          self.nixosModules.default
          ./examples/minimal.nix
        ];
      };

      # Each check is a file of its own, checks/NAME.nix, plus the standalone
      # module evaluations and the Rust workspace checks.
      checks.${system} =
        let
          files = lib.filterAttrs (file: type: type == "regular" && lib.hasSuffix ".nix" file) (
            builtins.readDir ./checks
          );
          args = {
            inherit
              self
              pkgs
              nixpkgs
              inputs
              system
              folded
              ;
            crates = {
              packages.${system} = cratePackages;
            };
            inherit (standalone) runnable;
          };
          own = lib.mapAttrs' (
            file: _: lib.nameValuePair (lib.removeSuffix ".nix" file) (import ./checks/${file} args)
          ) files;
          made = standalone.checks // lib.mapAttrs' (name: lib.nameValuePair "crates-${name}") cratesChecks;
          twice = builtins.attrNames (builtins.intersectAttrs own made);
        in
        if twice != [ ] then
          throw "checks/ has a file named for a check that's made below it too: ${toString twice}"
        else
          own // made;

      formatter.${system} = pkgs.nixfmt-tree;
    };
}
