# Rust toolchain updates under the example machine's Renovate config, as
# Renovate's own extraction, lookup, branching and post-upgrade executor run
# them:
# - rust-toolchain.toml and legacy rust-toolchain are extracted once by
#   Renovate's built-in rust-toolchain manager (rust-version datasource), with
#   no duplicate customManagers regex entry (FieldmouseWorks/burrow#1168);
# - a rust-toolchain bump refreshes any unpinned rust-overlay input (direct or
#   transitive, e.g. burrow/rust-overlay) in flake.lock on the same update so
#   the toolchain pin cannot outrun rust-overlay (FieldmouseWorks/burrow#1170);
# - non-flake repos, flakes without rust-overlay, commit-pinned rust-overlay,
#   non-toolchain branches, followOnly repos and the machine's own flake
#   (githubRepo) leave flake.lock untouched;
# - nix flake update failure surfaces as an artifact error (fail-closed);
# - allowedCommands matches only the exact policy command and lock-age's
#   release-ages stays at 3 days.
{ self, pkgs, ... }:
let
  configFile =
    self.nixosConfigurations.example.config.systemd.services.renovate.environment.RENOVATE_CONFIG_FILE;
  testScript = pkgs.writeText "renovate-rust-toolchain.mjs" ''
    import assert from "node:assert/strict";
    import cp from "node:child_process";
    import fs from "node:fs";
    import os from "node:os";
    import path from "node:path";

    const [renovate, configFile, releaseAgesFile] = process.argv.slice(2);
    const dist = `''${renovate}/lib/node_modules/renovate/dist`;
    const { getConfig } = await import(`''${dist}/config/defaults.js`);
    const { mergeChildConfig } = await import(`''${dist}/config/utils.js`);
    const { GlobalConfig } = await import(`''${dist}/config/global.js`);
    const { mergeRenovateConfig } = await import(`''${dist}/workers/repository/init/merge.js`);
    const { extractPackageFile } = await import(`''${dist}/modules/manager/index.js`);
    const { fetchUpdates } = await import(`''${dist}/workers/repository/process/fetch.js`);
    const { branchifyUpgrades } = await import(`''${dist}/workers/repository/updates/branchify.js`);
    const { default: executePostUpgradeCommands } = await import(`''${dist}/workers/repository/update/branch/execute-post-upgrade-commands.js`);
    const { RustVersionDatasource } = await import(`''${dist}/modules/datasource/rust-version/index.js`);
    const { initRepo, syncGit } = await import(`''${dist}/util/git/index.js`);
    const { regEx } = await import(`''${dist}/util/regex.js`);

    const rawConfig = JSON.parse(fs.readFileSync(configFile, "utf8"));

    // #1168: no duplicate rust-toolchain.toml customManagers entry.
    assert.deepEqual(rawConfig.customManagers ?? [], [], "expected no customManagers duplicating built-in rust-toolchain");

    // #1170: allowedCommands pins the exact rust-overlay refresh command.
    assert.ok(Array.isArray(rawConfig.allowedCommands) && rawConfig.allowedCommands.length >= 1, "expected allowedCommands entry");

    // Verify lock-age's release-ages still sees a 3-day max age (not lengthened).
    const agesOut = cp.execFileSync(process.execPath, [releaseAgesFile, renovate], {
      input: JSON.stringify(rawConfig),
      encoding: "utf8",
    });
    const ages = JSON.parse(agesOut).ages;
    assert.equal(Math.max(...ages), 3 * 24 * 60 * 60 * 1000, `expected max release age 3 days, got ''${JSON.stringify(ages)}`);

    const root = fs.mkdtempSync(path.join(os.tmpdir(), "renovate-rust-toolchain-"));
    const cacheDir = path.join(root, "cache");
    const fakeBin = path.join(root, "bin");
    const nixLog = path.join(root, "nix.log");
    const nixFail = path.join(root, "nix.fail");
    fs.mkdirSync(cacheDir, { recursive: true });
    fs.mkdirSync(fakeBin, { recursive: true });

    // Stand-in nix: records argv (NUL-separated per line) and mutates flake.lock
    // when invoked for `flake update ...`, or exits 1 when nixFail exists.
    fs.writeFileSync(
      path.join(fakeBin, "nix"),
      [
        `#!''${process.execPath}`,
        `const fs = require("node:fs");`,
        `fs.appendFileSync(''${JSON.stringify(nixLog)}, JSON.stringify(process.argv.slice(2)) + "\\n");`,
        `if (fs.existsSync(''${JSON.stringify(nixFail)})) {`,
        `  process.stderr.write("simulated nix flake update failure\\n");`,
        `  process.exit(1);`,
        `}`,
        `if (fs.existsSync("flake.lock")) {`,
        `  const lock = JSON.parse(fs.readFileSync("flake.lock", "utf8"));`,
        `  lock._updated = process.argv.slice(2);`,
        `  fs.writeFileSync("flake.lock", JSON.stringify(lock, null, 2) + "\\n");`,
        `}`,
      ].join("\n") + "\n",
      { mode: 0o755 },
    );
    process.env.PATH = `''${fakeBin}:''${process.env.PATH}`;

    const baseLocal = path.join(root, "extract");
    fs.mkdirSync(baseLocal, { recursive: true });
    GlobalConfig.set({
      requireConfig: "ignored",
      localDir: baseLocal,
      cacheDir,
      binarySource: "global",
      allowedCommands: rawConfig.allowedCommands,
    });

    const loadRepoConfig = async (repository) => {
      const cfg = await mergeRenovateConfig(mergeChildConfig(getConfig(), rawConfig));
      Object.assign(cfg, { repository, baseBranch: "main", repoIsOnboarded: true, errors: [], warnings: [] });
      return cfg;
    };

    // Stub rust-version datasource to offer 1.100.0 (aged 4 days, past the 3-day soak).
    RustVersionDatasource.prototype.getReleases = async () => ({
      homepage: "https://rust-lang.org/",
      sourceUrl: "https://github.com/rust-lang/rust",
      releases: [
        { version: "1.99.1", releaseTimestamp: "2026-10-01T00:00:00.000Z" },
        { version: "1.100.0", releaseTimestamp: "2026-11-12T00:00:00.000Z" },
      ],
    });

    const toolchainToml = '[toolchain]\nchannel = "1.99.1"\ncomponents = ["rustfmt", "clippy"]\nprofile = "minimal"\n';
    const legacyToolchain = "1.99.1\n";

    // #1168: extract both rust-toolchain.toml and legacy rust-toolchain through
    // built-in rust-toolchain and custom.regex; only rust-toolchain extracts them.
    {
      const cfg = await loadRepoConfig("sam/project");
      for (const [file, content] of [["crates/rust-toolchain.toml", toolchainToml], ["rust-toolchain", legacyToolchain]]) {
        const builtin = await extractPackageFile("rust-toolchain", content, file, mergeChildConfig(cfg, { manager: "rust-toolchain", ...cfg["rust-toolchain"] }));
        assert.equal(builtin?.deps?.length, 1, `expected built-in rust-toolchain to extract 1 dep from ''${file}`);
        assert.equal(builtin.deps[0].depName, "rust");
        assert.equal(builtin.deps[0].datasource, "rust-version");
        assert.equal(builtin.deps[0].currentValue, "1.99.1");

        const custom = await extractPackageFile("custom.regex", content, file, mergeChildConfig(cfg, { manager: "custom.regex", ...cfg["custom.regex"] }));
        assert.equal(custom?.deps?.length ?? 0, 0, `expected custom.regex to extract 0 deps from ''${file}`);
      }

      // End-to-end fetchUpdates + branchifyUpgrades: exactly one rust upgrade in
      // renovate/dependencies, with the rust-overlay postUpgradeTasks attached.
      const res = await extractPackageFile("rust-toolchain", toolchainToml, "crates/rust-toolchain.toml", mergeChildConfig(cfg, { manager: "rust-toolchain", ...cfg["rust-toolchain"] }));
      const packageFiles = { "rust-toolchain": [{ packageFile: "crates/rust-toolchain.toml", ...res }] };
      await fetchUpdates(cfg, packageFiles);
      const { branches } = await branchifyUpgrades(cfg, packageFiles);
      const depsBranches = branches.filter((b) => !b.isLockFileMaintenance);
      assert.equal(depsBranches.length, 1, `expected 1 branch, got ''${depsBranches.map((b) => b.branchName).join(", ")}`);
      assert.equal(depsBranches[0].branchName, "renovate/dependencies");
      assert.equal(depsBranches[0].upgrades.length, 1, "expected exactly 1 rust upgrade (no duplicate)");
      const upgrade = depsBranches[0].upgrades[0];
      assert.equal(upgrade.manager, "rust-toolchain");
      assert.equal(upgrade.datasource, "rust-version");
      assert.equal(upgrade.newValue, "1.100.0");
      assert.equal(upgrade.minimumReleaseAge, "3 days");
      assert.equal(upgrade.postUpgradeTasks?.commands?.length, 1, "expected rust-overlay postUpgradeTasks command");
      assert.deepEqual(upgrade.postUpgradeTasks?.fileFilters, ["flake.lock"]);
      assert.equal(upgrade.postUpgradeTasks?.executionMode, "update");

      // Strict allowedCommands check via Renovate's RE2 regex engine.
      const cmd = upgrade.postUpgradeTasks.commands[0];
      assert.ok(rawConfig.allowedCommands.some((p) => regEx(p).test(cmd)), "policy command must match allowedCommands");
      assert.ok(!rawConfig.allowedCommands.some((p) => regEx(p).test(`''${cmd} ; true`)), "tampered command must not match allowedCommands");
    }

    // followOnly repo (sam/kept): rust-toolchain stays disabled.
    {
      const cfg = await loadRepoConfig("sam/kept");
      const res = await extractPackageFile("rust-toolchain", toolchainToml, "crates/rust-toolchain.toml", mergeChildConfig(cfg, { manager: "rust-toolchain", ...cfg["rust-toolchain"] }));
      const packageFiles = { "rust-toolchain": [{ packageFile: "crates/rust-toolchain.toml", ...res }] };
      await fetchUpdates(cfg, packageFiles);
      const { branches } = await branchifyUpgrades(cfg, packageFiles);
      assert.equal(branches.filter((b) => !b.isLockFileMaintenance).length, 0, "followOnly repo must not open rust-toolchain branches");
    }

    // Helper: create a fresh local git repo with bare origin, run Renovate's
    // executePostUpgradeCommands on the branch produced by our config.
    let caseNo = 0;
    const runPostUpgrade = async ({ repository = "sam/project", files, failNix = false, cargoOnly = false }) => {
      caseNo += 1;
      const caseDir = path.join(root, `case-''${caseNo}`);
      const originDir = path.join(caseDir, "origin.git");
      const repoDir = path.join(caseDir, "repo");
      fs.mkdirSync(originDir, { recursive: true });
      fs.mkdirSync(repoDir, { recursive: true });
      cp.execFileSync("git", ["init", "--bare", "-q", "-b", "main", originDir]);
      cp.execFileSync("git", ["init", "-q", "-b", "main", repoDir]);
      cp.execFileSync("git", ["-C", repoDir, "config", "user.email", "test@example.com"]);
      cp.execFileSync("git", ["-C", repoDir, "config", "user.name", "Test"]);
      for (const [rel, content] of Object.entries(files)) {
        const full = path.join(repoDir, rel);
        fs.mkdirSync(path.dirname(full), { recursive: true });
        fs.writeFileSync(full, content);
      }
      cp.execFileSync("git", ["-C", repoDir, "add", "."]);
      cp.execFileSync("git", ["-C", repoDir, "commit", "-q", "-m", "init"]);
      cp.execFileSync("git", ["-C", repoDir, "remote", "add", "origin", originDir]);
      cp.execFileSync("git", ["-C", repoDir, "push", "-q", "origin", "main"]);

      fs.rmSync(nixLog, { force: true });
      fs.rmSync(nixFail, { force: true });
      if (failNix) fs.writeFileSync(nixFail, "1");

      GlobalConfig.set({
        requireConfig: "ignored",
        localDir: repoDir,
        cacheDir,
        binarySource: "global",
        allowedCommands: rawConfig.allowedCommands,
      });
      await initRepo({
        repository,
        baseBranch: "main",
        defaultBranch: "main",
        currentBranch: "main",
        url: originDir,
      });
      await syncGit();

      const cfg = await loadRepoConfig(repository);
      let branch;
      let updatedPackageFiles;
      if (cargoOnly) {
        const packageFiles = {
          cargo: [{
            packageFile: "Cargo.toml",
            deps: [{
              depName: "serde",
              packageName: "serde",
              datasource: "crate",
              currentValue: "1.0.0",
              currentVersion: "1.0.0",
              updates: [{ updateType: "minor", newValue: "1.1.0", newVersion: "1.1.0", releaseTimestamp: "2026-10-01T00:00:00Z" }],
            }],
          }],
        };
        const { branches } = await branchifyUpgrades(cfg, packageFiles);
        branch = branches.find((b) => !b.isLockFileMaintenance);
        updatedPackageFiles = [{ type: "addition", path: "Cargo.toml", contents: files["Cargo.toml"] }];
      } else {
        const res = await extractPackageFile("rust-toolchain", toolchainToml, "crates/rust-toolchain.toml", mergeChildConfig(cfg, { manager: "rust-toolchain", ...cfg["rust-toolchain"] }));
        const packageFiles = { "rust-toolchain": [{ packageFile: "crates/rust-toolchain.toml", ...res }] };
        await fetchUpdates(cfg, packageFiles);
        const { branches } = await branchifyUpgrades(cfg, packageFiles);
        branch = branches.find((b) => !b.isLockFileMaintenance);
        updatedPackageFiles = [{
          type: "addition",
          path: "crates/rust-toolchain.toml",
          contents: toolchainToml.replace("1.99.1", "1.100.0"),
        }];
      }

      const result = await executePostUpgradeCommands({
        ...branch,
        updatedPackageFiles,
        updatedArtifacts: [],
        artifactErrors: [],
      });
      const calls = fs.existsSync(nixLog)
        ? fs.readFileSync(nixLog, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l))
        : [];
      return { result, calls };
    };

    const narHash = "sha256-V062oHtqsndvwU2wlks6DGDsU3cMx/gc5d8TAgTyr6Y=";
    const overlayNode = (extraOrig = {}) => ({
      locked: { lastModified: 1795689650, narHash, ref: "refs/heads/master", rev: "1111111111111111111111111111111111111111", shallow: true, type: "git", url: "https://github.com/oxalica/rust-overlay" },
      original: { shallow: true, type: "git", url: "https://github.com/oxalica/rust-overlay", ...extraOrig },
    });

    // Case 1: direct root rust-overlay input (burrow / Conary layout).
    {
      const lock = {
        version: 7,
        root: "root",
        nodes: {
          root: { inputs: { nixpkgs: "nixpkgs", "rust-overlay": "rust-overlay" } },
          nixpkgs: { locked: { type: "github", owner: "NixOS", repo: "nixpkgs", rev: "aaaa" }, original: { type: "github", owner: "NixOS", repo: "nixpkgs" } },
          "rust-overlay": overlayNode(),
        },
      };
      const { result, calls } = await runPostUpgrade({
        files: {
          "crates/rust-toolchain.toml": toolchainToml,
          "flake.nix": "{ outputs = { self }: {}; }\n",
          "flake.lock": JSON.stringify(lock, null, 2) + "\n",
        },
      });
      assert.deepEqual(result.artifactErrors, [], `unexpected artifact errors: ''${JSON.stringify(result.artifactErrors)}`);
      assert.deepEqual(calls, [["--extra-experimental-features", "nix-command flakes", "flake", "update", "rust-overlay"]]);
      assert.deepEqual(result.updatedArtifacts.map((a) => a.path), ["flake.lock"]);
    }

    // Case 2: transitive burrow/rust-overlay input (burrow.lib.project layout,
    // including a follows alias on root that must not be passed as its own input).
    {
      const lock = {
        version: 7,
        root: "root",
        nodes: {
          root: { inputs: { burrow: "burrow", "rust-overlay": ["burrow", "rust-overlay"] } },
          burrow: {
            inputs: { "rust-overlay": "rust-overlay" },
            locked: { type: "git", url: "https://github.com/FieldmouseWorks/burrow", ref: "main", rev: "2222222222222222222222222222222222222222" },
            original: { type: "git", url: "https://github.com/FieldmouseWorks/burrow", ref: "main", rev: "2222222222222222222222222222222222222222" },
          },
          "rust-overlay": overlayNode(),
        },
      };
      const { result, calls } = await runPostUpgrade({
        files: {
          "crates/rust-toolchain.toml": toolchainToml,
          "flake.nix": "{ outputs = { self }: {}; }\n",
          "flake.lock": JSON.stringify(lock, null, 2) + "\n",
        },
      });
      assert.deepEqual(result.artifactErrors, []);
      assert.deepEqual(calls, [["--extra-experimental-features", "nix-command flakes", "flake", "update", "burrow/rust-overlay"]]);
      assert.deepEqual(result.updatedArtifacts.map((a) => a.path), ["flake.lock"]);
    }

    // Case 3: custom-named input pointing at github:oxalica/rust-overlay.
    {
      const lock = {
        version: 7,
        root: "root",
        nodes: {
          root: { inputs: { "my-rust": "my-rust" } },
          "my-rust": {
            locked: { type: "github", owner: "oxalica", repo: "rust-overlay", rev: "1111" },
            original: { type: "github", owner: "oxalica", repo: "rust-overlay" },
          },
        },
      };
      const { result, calls } = await runPostUpgrade({
        files: {
          "crates/rust-toolchain.toml": toolchainToml,
          "flake.nix": "{ outputs = { self }: {}; }\n",
          "flake.lock": JSON.stringify(lock, null, 2) + "\n",
        },
      });
      assert.deepEqual(result.artifactErrors, []);
      assert.deepEqual(calls, [["--extra-experimental-features", "nix-command flakes", "flake", "update", "my-rust"]]);
    }

    // Case 4: no-op when repo has no flake.lock (plain Cargo repo).
    {
      const { result, calls } = await runPostUpgrade({
        files: { "crates/rust-toolchain.toml": toolchainToml },
      });
      assert.deepEqual(result.artifactErrors, []);
      assert.deepEqual(calls, []);
      assert.deepEqual(result.updatedArtifacts, []);
    }

    // Case 5: no-op when flake.lock has no rust-overlay input.
    {
      const lock = {
        version: 7,
        root: "root",
        nodes: {
          root: { inputs: { nixpkgs: "nixpkgs" } },
          nixpkgs: { locked: { type: "github", owner: "NixOS", repo: "nixpkgs", rev: "aaaa" }, original: { type: "github", owner: "NixOS", repo: "nixpkgs" } },
        },
      };
      const { result, calls } = await runPostUpgrade({
        files: {
          "crates/rust-toolchain.toml": toolchainToml,
          "flake.nix": "{ outputs = { self }: {}; }\n",
          "flake.lock": JSON.stringify(lock, null, 2) + "\n",
        },
      });
      assert.deepEqual(result.artifactErrors, []);
      assert.deepEqual(calls, []);
      assert.deepEqual(result.updatedArtifacts, []);
    }

    // Case 6: no-op when rust-overlay is explicitly commit-pinned in flake.nix.
    {
      const lock = {
        version: 7,
        root: "root",
        nodes: {
          root: { inputs: { "rust-overlay": "rust-overlay" } },
          "rust-overlay": overlayNode({ rev: "1111111111111111111111111111111111111111" }),
        },
      };
      const { result, calls } = await runPostUpgrade({
        files: {
          "crates/rust-toolchain.toml": toolchainToml,
          "flake.nix": "{ outputs = { self }: {}; }\n",
          "flake.lock": JSON.stringify(lock, null, 2) + "\n",
        },
      });
      assert.deepEqual(result.artifactErrors, []);
      assert.deepEqual(calls, []);
      assert.deepEqual(result.updatedArtifacts, []);
    }

    // Case 7: no-op on a dependencies branch without a rust-toolchain upgrade.
    {
      const lock = {
        version: 7,
        root: "root",
        nodes: {
          root: { inputs: { "rust-overlay": "rust-overlay" } },
          "rust-overlay": overlayNode(),
        },
      };
      const { result, calls } = await runPostUpgrade({
        cargoOnly: true,
        files: {
          "Cargo.toml": '[package]\nname = "x"\nversion = "0.1.0"\n[dependencies]\nserde = "1.0.0"\n',
          "flake.nix": "{ outputs = { self }: {}; }\n",
          "flake.lock": JSON.stringify(lock, null, 2) + "\n",
        },
      });
      assert.deepEqual(result.artifactErrors, []);
      assert.deepEqual(calls, []);
      assert.deepEqual(result.updatedArtifacts, []);
    }

    // Case 8: machine's own flake (githubRepo = sam/homelab) never touches flake.lock.
    {
      const lock = {
        version: 7,
        root: "root",
        nodes: {
          root: { inputs: { "rust-overlay": "rust-overlay" } },
          "rust-overlay": overlayNode(),
        },
      };
      const { result, calls } = await runPostUpgrade({
        repository: "sam/homelab",
        files: {
          "crates/rust-toolchain.toml": toolchainToml,
          "flake.nix": "{ outputs = { self }: {}; }\n",
          "flake.lock": JSON.stringify(lock, null, 2) + "\n",
        },
      });
      assert.deepEqual(result.artifactErrors, []);
      assert.deepEqual(calls, []);
      assert.deepEqual(result.updatedArtifacts, []);
    }

    // Case 9: nix flake update failure fails closed as an artifactError.
    {
      const lock = {
        version: 7,
        root: "root",
        nodes: {
          root: { inputs: { "rust-overlay": "rust-overlay" } },
          "rust-overlay": overlayNode(),
        },
      };
      const { result, calls } = await runPostUpgrade({
        failNix: true,
        files: {
          "crates/rust-toolchain.toml": toolchainToml,
          "flake.nix": "{ outputs = { self }: {}; }\n",
          "flake.lock": JSON.stringify(lock, null, 2) + "\n",
        },
      });
      assert.equal(calls.length, 1);
      assert.equal(result.artifactErrors.length, 1, "expected nix flake update failure to record an artifactError");
      assert.match(result.artifactErrors[0].stderr, /simulated nix flake update failure/);
    }

    console.log("renovate-rust-toolchain: ok");
  '';
in
pkgs.runCommand "renovate-rust-toolchain-check"
  {
    nativeBuildInputs = [
      pkgs.git
      pkgs.nodejs_24
    ];
  }
  ''
    export HOME=$TMPDIR
    LOG_LEVEL=fatal ${pkgs.lib.getExe pkgs.nodejs_24} ${testScript} ${pkgs.renovate} ${configFile} ${../modules/updates/release-ages.mjs}
    touch $out
  ''
