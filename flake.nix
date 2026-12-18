{
  description = "burrow: NixOS modules for a self-operating machine";

  # Inputs are git+https rather than github: so they also fetch from sandboxes
  # that only allow plain git reads of GitHub.
  inputs = {
    nixpkgs.url = "git+https://github.com/NixOS/nixpkgs?ref=nixos-26.05&shallow=1";
    # sccache 0.19 (client-side mode in modules/rust-cache.nix) tracks unstable.
    nixpkgs-unstable.url = "git+https://github.com/NixOS/nixpkgs?ref=nixos-unstable&shallow=1";
    # Projects' toolchains and gates (lib/project.nix).
    rust-overlay = {
      url = "git+https://github.com/oxalica/rust-overlay?shallow=1";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "git+https://github.com/ipetkov/crane?shallow=1";
    conary = {
      url = "git+https://github.com/FieldmouseWorks/Conary?ref=main&rev=f9919c4841a4c9a407a5f1551c81912b0d24a189";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.rust-overlay.follows = "rust-overlay";
      inputs.crane.follows = "crane";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      crane,
      conary,
      ...
    }@inputs:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};

      # Each module gets burrow's own inputs, a key, so importing one twice
      # (say, on its own and via default) is harmless, and its file, so what it
      # defines says where it came from rather than nixpkgs' flake.nix.
      applied = nixpkgs.lib.genAttrs names (name: import ./modules/${name}.nix inputs);
      module = name: {
        _file = toString ./modules/${name}.nix;
        key = "burrow/${name}";
        imports = [ applied.${name} ];
      };
      # The ledger's machines take Conary at the rev burrow's crates link
      # (packages.conary); burrow's checks build theirs with a stand-in for
      # its `cn`, which passes the files their build loads (`cn policy`) and
      # nothing else.
      cnStandIn = pkgs.writeShellScriptBin "cn" ''[ "$1" = policy ] && exit 0; exit 1'';
      names = [
        "health"
        "undo"
        "switch"
        "notify"
        "robot"
        "ops"
        "toolbox"
        "ledger"
        "browser"
        "heartbeat"
        "backup"
        "github"
        "rust-cache"
        "cpu"
        "builds"
      ];
      # Each module evaluated on its own (standalone-NAME), and what keeps
      # a machine runnable (the example's held to it too).
      standalone = import ./tests/standalone-checks.nix {
        inherit
          self
          nixpkgs
          pkgs
          names
          cnStandIn
          ;
      };
      # Compatibility aliases for kept programs exported under their
      # historical package names (checks/package-aliases.nix holds each to its program).
      folded = {
        burrow-switch = [ "burrow-boot" ];
        burrow-health = [
          "burrow-heartbeat"
          "burrow-notify"
        ];
        burrow-ops = [ "burrow-robot" ];
        burrow-conary = [
          "burrow-ledger-access"
          "burrow-ledger-sync"
        ];
        burrow-flake-check = [ "flaky" ];
      };
      # burrow's own programs, one Cargo workspace (crates/): their package
      # and their gate, built for every platform lib/project.nix knows. Its
      # tests include the shared workflows' (crates/burrow-flake-check/tests/workflows), which
      # read these files and run git, jq and nix, and the gate's run its VM
      # tests in a slot of the real heavy (burrow-heavy); gh-token's make keys
      # with openssl, burrow-house's read the canon's
      # crate map (docs/CANON.md), baseline_docs's the docs those tests read
      # (docs/baseline-docs.json) and their links, and burrow-test's build two
      # checkouts with the repo's .cargo. No test reads README.md, AGENTS.md,
      # CLAUDE.md or any other doc under docs/: they're the docs lane's
      # (.github/workflows/flake.yml). Their nix is the newest, as the hosted
      # runners' install-nix is: the build store's shadow (burrow-flake-check)
      # asks an HTTP store about paths nobody has, which only a newer nix fails
      # on (burrow#1223).
      crates = self.lib.project {
        inherit self;
        rust = {
          dir = "crates";
          members = true;
          include = [
            ".cargo"
            ".github/workflows"
            ".github/flake-check"
            "templates/project/.github/workflows/flake.yml"
            "templates/project/.github/workflows/flake-retarget.yml"
            "docs/baseline-docs.json"
            "house"
          ]
          ++ builtins.fromJSON (builtins.readFile ./docs/baseline-docs.json);
          testInputs = pkgs: [
            pkgs.rustc
            pkgs.git
            pkgs.gh
            pkgs.jq
            pkgs.nixVersions.latest
            pkgs.util-linux
            pkgs.openssl
            pkgs.curl
            pkgs.python3
          ];
          # Their tests are lints over every crate's: the workflows' that
          # tests install executables one way and that the negative run
          # finds every test file, and burrow-test's that tests find the
          # repo and run programs through it.
          readsTests = [
            "burrow-flake-check"
            "burrow-test"
          ];
          # The workflows' gate tests run the real heavy, burrow-heavy's
          # program, from beside their own executables, which `cargo test
          # -p burrow-flake-check` doesn't build: its check builds it first,
          # in the same target directory, on the shared dependency build.
          testBins = {
            burrow-flake-check = [ "burrow-heavy" ];
          };
        };
      };
      # A workspace below its repo's root whose test reads a file outside
      # it: lib/project.nix's `include`, for its checks.
      houseInclude = self.lib.project {
        self = ./tests/house/rust-include;
        systems = [ system ];
        rust = {
          dir = "ws";
          include = [ "spec/fact.txt" ];
        };
      };
      # A workspace whose build script finds a native library with
      # pkg-config: lib/project.nix's native inputs, for its checks.
      houseNative = {
        nativeBuildInputs = pkgs: [ pkgs.pkg-config ];
        buildInputs = pkgs: [ pkgs.zlib ];
      };
    in
    {
      # A project's dev shell and gate in a few lines; see lib/project.nix.
      lib.project = import ./lib/project.nix { inherit nixpkgs rust-overlay crane; };
      lib.burrowAlignmentCheck = import ./lib/burrow-alignment.nix;
      # The Conary burrow's crates link (crates/Cargo.lock), and the ledger's
      # package by default.
      lib.conary = import ./lib/conary.nix {
        inherit (nixpkgs) lib;
        inherit conary;
      };

      templates.default = {
        path = ./templates/project;
        description = "A project whose gate is its flake (burrow.lib.project)";
      };

      nixosModules = nixpkgs.lib.genAttrs names module // {
        default = {
          key = "burrow/default";
          imports = map module names;
        };
      };

      # burrow's programs, each crate's a package of its own, which is what
      # a module runs, for each platform they're built for, and flake-gate,
      # for a machine to install. There's no package of them all: a module
      # that ran one from it would change with every crate.
      packages = nixpkgs.lib.foldl' nixpkgs.lib.recursiveUpdate { } [
        (nixpkgs.lib.mapAttrs (
          _: p:
          builtins.removeAttrs p [ "default" ]
          // nixpkgs.lib.concatMapAttrs (
            crate: programs:
            nixpkgs.lib.genAttrs programs (
              program:
              p.${crate}
              // {
                meta = (p.${crate}.meta or { }) // {
                  mainProgram = program;
                };
              }
            )
          ) folded
        ) crates.packages)
        { ${system}.flake-gate = pkgs.callPackage ./tools/flake-gate/package.nix { }; }
        # Conary at that pin: burrow.ledger.package's default, for every
        # platform the crates are built for.
        (nixpkgs.lib.mapAttrs (sys: _: {
          conary = (self.lib.conary.flake { inherit nixpkgs rust-overlay crane; }).packages.${sys}.default;
        }) crates.packages)
      ];

      # A bare machine with every module on, for the checks and as an example.
      nixosConfigurations.example = nixpkgs.lib.nixosSystem {
        modules = [
          self.nixosModules.default
          ./examples/minimal.nix
        ];
      };

      # Each check is a file of its own, checks/NAME.nix, so a PR that adds
      # one touches no file another PR does: when they were all here, this
      # was the file burrow's PRs conflicted on most. A check's name is its
      # file's, read without evaluating it, so the gate's legs can still
      # evaluate each one apart. The ones a function makes many of follow.
      checks.${system} =
        let
          files = nixpkgs.lib.filterAttrs (
            file: type: type == "regular" && nixpkgs.lib.hasSuffix ".nix" file
          ) (builtins.readDir ./checks);
          args = {
            inherit
              self
              pkgs
              nixpkgs
              inputs
              system
              crates
              houseInclude
              houseNative
              cnStandIn
              folded
              ;
            inherit (standalone) runnable;
          };
          own = nixpkgs.lib.mapAttrs' (
            file: _:
            nixpkgs.lib.nameValuePair (nixpkgs.lib.removeSuffix ".nix" file) (import ./checks/${file} args)
          ) files;
          made =
            # lib/project.nix's rust.members: each program a package of its own.
            import ./tests/house-members.nix { inherit self pkgs; }
            // standalone.checks
            // nixpkgs.lib.mapAttrs' (name: nixpkgs.lib.nameValuePair "crates-${name}") crates.checks.${system}
            // nixpkgs.lib.mapAttrs' (name: nixpkgs.lib.nameValuePair "house-${name}") (
              let
                # A project's testFiles are from its own root; burrow's
                # negative run reads them from burrow's.
                at =
                  dir:
                  nixpkgs.lib.mapAttrs (
                    _: c: if c ? testFiles then c // { testFiles = map (g: "${dir}/${g}") c.testFiles; } else c
                  );
              in
              # lib/project.nix's own gates, on the smallest projects that have them.
              at "tests/house/rust"
                (self.lib.project {
                  self = ./tests/house/rust;
                  systems = [ system ];
                  rust.testInputs = pkgs: [ pkgs.git ];
                }).checks.${system}
              // nixpkgs.lib.mapAttrs' (name: nixpkgs.lib.nameValuePair "native-${name}") (
                at "tests/house/rust-native"
                  (self.lib.project {
                    self = ./tests/house/rust-native;
                    systems = [ system ];
                    rust = houseNative;
                  }).checks.${system}
              )
              //
                at "tests/house/python"
                  (self.lib.project {
                    self = ./tests/house/python;
                    systems = [ system ];
                    python = {
                      format = true;
                    };
                  }).checks.${system}
              // nixpkgs.lib.mapAttrs' (name: nixpkgs.lib.nameValuePair "include-${name}") (
                at "tests/house/rust-include" houseInclude.checks.${system}
              )
            );
          twice = builtins.attrNames (builtins.intersectAttrs own made);
        in
        if twice != [ ] then
          throw "checks/ has a file named for a check that's made below it too: ${toString twice}"
        else
          own // made;

      formatter.${system} = pkgs.nixfmt-rfc-style;
    };
}
