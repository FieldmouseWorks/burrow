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
        "settings"
        "health"
        "undo"
        "switch"
        "notify"
        "robot"
        "ops"
        "toolbox"
        "events"
        "ledger"
        "browser"
        "heartbeat"
        "backup"
        "github"
        "rust-cache"
        "cpu"
        "builds"
      ];
      # Each module on its own, with only what it imports, in a check of its
      # own (standalone-NAME), so the gate's legs share the evaluations out:
      # evaluating is the check, so these build nothing. A service that says
      # how it runs (a Type) has something to run too: systemd refuses one
      # without ExecStart or ExecStop, and only when it starts. A module that
      # registers a burrow-events handler has burrow-events to run it. And a
      # memory cap holds swap to it too: a unit that may swap outgrows its
      # cap without ever reaching it, and the machine thrashes rather than
      # the kernel killing inside the cap. The example is held to the same.
      runnable =
        name: machine:
        let
          sd = machine.config.systemd;
          s = sd.services;
          empty = builtins.filter (
            n:
            s.${n}.enable
            && s.${n}.serviceConfig ? Type
            && !(s.${n}.serviceConfig ? ExecStart || s.${n}.serviceConfig ? ExecStop)
          ) (builtins.attrNames s);
          unrun = machine.config.burrow.events.handlers or { } != { } && !(s ? burrow-events);
          swapping =
            builtins.concatMap
              (
                {
                  kind,
                  units,
                  section,
                }:
                builtins.concatMap (
                  n:
                  let
                    c = units.${n}.${section};
                  in
                  nixpkgs.lib.optional (
                    toString (c.MemoryMax or "infinity") != "infinity" && toString (c.MemorySwapMax or "") != "0"
                  ) "${kind} ${n}"
                ) (builtins.attrNames units)
              )
              [
                {
                  kind = "service";
                  units = s;
                  section = "serviceConfig";
                }
                {
                  kind = "slice";
                  units = sd.slices;
                  section = "sliceConfig";
                }
                {
                  kind = "user service";
                  units = sd.user.services;
                  section = "serviceConfig";
                }
                {
                  kind = "user slice";
                  units = sd.user.slices;
                  section = "sliceConfig";
                }
              ];
        in
        if empty != [ ] then
          throw "${name}: services with nothing to run: ${builtins.concatStringsSep ", " empty}"
        else if unrun then
          throw "${name}: burrow-events handlers with no burrow-events to start them"
        else if swapping != [ ] then
          throw "${name}: memory caps that let their units swap (give each MemorySwapMax = 0): ${builtins.concatStringsSep ", " swapping}"
        else
          machine;
      standalone =
        name:
        let
          machine = nixpkgs.lib.nixosSystem {
            modules = [
              self.nixosModules.${name}
              ./examples/machine.nix
              (nixpkgs.lib.optionalAttrs (name == "robot") { burrow.robot.serverIp = "203.0.113.7"; })
              (nixpkgs.lib.optionalAttrs (name == "undo") { burrow.undo.datasets = [ "rpool/safe/data" ]; })
              (nixpkgs.lib.optionalAttrs (name == "backup") {
                burrow.backup = {
                  repository = "rclone:offsite:backups/burrow";
                  passwordFile = "/run/secrets/backup-password";
                  rcloneConfigFile = "/run/secrets/backup-rclone";
                  datasets = [ "rpool/safe/data" ];
                };
              })
              (nixpkgs.lib.optionalAttrs (name == "ledger") {
                burrow.ledger = {
                  package = cnStandIn;
                  owners = [ "sam" ];
                  anchorRepo = "sam/homelab";
                  reviewers = [
                    {
                      login = "sams-steward[bot]";
                      id = 123457;
                    }
                  ];
                  sessionLinks = [ "sam/homelab" ];
                  daemon = true;
                };
              })
              (nixpkgs.lib.optionalAttrs (name == "builds") {
                burrow.builds = {
                  host = "example.org";
                  repos = [ "sam/homelab" ];
                };
                burrow.ledger = {
                  enable = true;
                  package = cnStandIn;
                  anchorRepo = "sam/homelab";
                  reviewers = [
                    {
                      login = "sams-steward[bot]";
                      id = 123457;
                    }
                  ];
                };
                burrow.github = {
                  machinery = "workers";
                  apps.workers = {
                    id = 2;
                    accountId = 3;
                    slug = "sam-workers";
                    keyFile = "/run/secrets/workers-key";
                  };
                };
              })
              (nixpkgs.lib.optionalAttrs (name == "events") {
                burrow.events = {
                  host = "example.org";
                  secretFile = "/run/secrets/burrow-webhook";
                };
              })
              # settings, health, and github have no switch: settings/health are active
              # when imported, and github activates with an App to serve.
              (
                if name == "settings" || name == "health" then
                  { }
                else if name == "github" then
                  {
                    burrow.github.apps.workers = {
                      id = 2;
                      accountId = 3;
                      slug = "sam-workers";
                      keyFile = "/run/secrets/workers-key";
                    };
                  }
                else
                  { burrow.${{ rust-cache = "rustCache"; }.${name} or name}.enable = true; }
              )
            ];
          };
        in
        pkgs.writeText "burrow-standalone-${name}" "${builtins.unsafeDiscardStringContext (runnable name machine).config.system.build.toplevel.drvPath}\n";
      # burrow's own programs, one Cargo workspace (crates/): their package
      # and their gate, built for every platform lib/project.nix knows. Its
      # tests include the shared workflows' (crates/burrow-flake-check/tests/workflows), which
      # read these files and run git, jq and nix, and the gate's run its VM
      # tests in a slot of the real heavy (burrow-heavy); gh-token's make keys
      # with openssl, burrow-house's read burrow's own house blocks, the canon's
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
      # The Conary burrow's crates link (crates/Cargo.lock), and the ledger's
      # package by default.
      lib.conary = import ./lib/conary.nix { inherit (nixpkgs) lib; };
      lib.rolePolicyCheck = import ./lib/role-policy.nix { inherit self; };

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
          let
            # A folded crate's old package: the crate it folded into, run as
            # the program it was.
            alias =
              crate: program:
              p.${crate}
              // {
                meta = (p.${crate}.meta or { }) // {
                  mainProgram = program;
                };
              };
          in
          builtins.removeAttrs p [ "default" ]
          // {
            # Compatibility aliases for kept programs exported under their
            # historical package names.
            burrow-boot = alias "burrow-switch" "burrow-boot";
            burrow-heartbeat = alias "burrow-health" "burrow-heartbeat";
            burrow-notify = alias "burrow-health" "burrow-notify";
            burrow-robot = alias "burrow-ops" "burrow-robot";
            burrow-firmware = alias "burrow-ops" "burrow-firmware";
            house-sync = alias "burrow-house" "house-sync";
          }
          // nixpkgs.lib.genAttrs [ "burrow-ledger-access" "burrow-ledger-sync" ] (alias "burrow-conary")
          // nixpkgs.lib.genAttrs [ "burrow-engines-door" "burrow-example-plugin" ] (alias "burrow-settings")
          // {
            flaky = alias "burrow-flake-check" "flaky";
          }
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
              runnable
              standalone
              cnStandIn
              ;
          };
          own = nixpkgs.lib.mapAttrs' (
            file: _:
            nixpkgs.lib.nameValuePair (nixpkgs.lib.removeSuffix ".nix" file) (import ./checks/${file} args)
          ) files;
          made =
            # lib/project.nix's rust.members: each program a package of its own.
            import ./tests/house-members.nix { inherit self pkgs; }
            // nixpkgs.lib.listToAttrs (
              map (name: nixpkgs.lib.nameValuePair "standalone-${name}" (standalone name)) names
            )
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
