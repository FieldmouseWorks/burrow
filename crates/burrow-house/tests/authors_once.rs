use std::fs;
use std::path::Path;

use burrow_house::authors::{Kind, Options, check_nix, check_tree};

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

const CANONICAL_COMMON: &str = r#"
inputs: { lib, ... }: {
  options.burrow = {
    authors = lib.mkOption {
      type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
      default = [ ];
    };
  };
}
"#;

const SYNTHETIC_TREE: &[(&str, &str)] = &[
    (
        "modules/common.nix",
        r#"inputs: {
          imports = [
            ({ lib, ... }: {
              options.burrow = {
                authors = lib.mkOption {
                  type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
                  default = [ ];
                };
              };
            })
          ];
        }"#,
    ),
    (
        "modules/probe.nix",
        r#"inputs: { config, lib, ... }:
        let
          cfg = config.burrow.probe;
          settings = { inherit (cfg) repo label; inherit (config.burrow) authors; };
        in {
          options.burrow.probe.repo = lib.mkOption { default = ""; };
          config = lib.mkIf cfg.enable {
            assertions = [{ assertion = config.burrow.authors != [ ]; }];
            burrow.claude.referenceMd = "${lib.concatStringsSep " or " (map (a: a.login) config.burrow.authors)}";
          };
        }"#,
    ),
    (
        "modules/proj.nix",
        r#"inputs: { config, lib, pkgs, ... }:
        let
          cfg = config.burrow.proj;
          enginesConfig = pkgs.writeText "engines.json" (builtins.toJSON {
            inherit (cfg.engines.door) repo label;
            inherit (config.burrow) authors;
          });
          configFile = pkgs.writeText "proj.json" (builtins.toJSON {
            inbox = {
              inherit (cfg.inbox) labels;
              inherit (config.burrow) authors;
            };
          });
        in {
          config = lib.mkMerge [
            (lib.mkIf cfg.engines.door.enable {
              assertions = [{ assertion = config.burrow.authors != [ ]; }];
            })
            (lib.mkIf cfg.inbox.enable {
              assertions = [{ assertion = config.burrow.authors != [ ]; }];
            })
          ];
        }"#,
    ),
    (
        "modules/ledger.nix",
        r#"inputs: { config, lib, pkgs, ... }:
        let
          cfg = config.burrow.ledger;
          githubAuthor = import ../lib/github-author.nix { inherit lib; };
          doorConfig = pkgs.writeText "door.json" (builtins.toJSON {
            inherit (cfg.door) repo label;
            inherit (config.burrow) authors;
          });
        in {
          options.burrow.ledger = {
            reviewers = lib.mkOption { type = lib.types.listOf githubAuthor; default = [ ]; };
            reviewAuthors = lib.mkOption { type = lib.types.listOf githubAuthor; default = [ ]; };
            env = lib.mkOption { default = { CONARY_REVIEW_AUTHORS = ""; }; };
          };
          config = lib.mkIf cfg.enable {
            assertions = [{ assertion = cfg.door.enable -> config.burrow.authors != [ ]; }];
          };
        }"#,
    ),
    (
        "modules/settings.nix",
        r#"inputs: { config, lib, pkgs, ... }:
        let
          cfg = config.burrow.settings;
          door = pkgs.writeText "settings-door.json" (builtins.toJSON {
            inherit (cfg.door) repo label;
            inherit (config.burrow) authors;
          });
        in {
          options.burrow.settings.owners = lib.mkOption {
            type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
            default = lib.filter (a: !lib.hasSuffix "[bot]" a.login) config.burrow.authors;
          };
          config = lib.mkIf cfg.door.enable {
            assertions = [{ assertion = config.burrow.authors != [ ]; }];
          };
        }"#,
    ),
    (
        "modules/settings/tracked.nix",
        r#"{ lib, options }: lib.genAttrs [ "authors" "proj.maxJobs" ] (n: n)"#,
    ),
    (
        "modules/autoland.nix",
        r#"inputs: { config, lib, ... }:
        let
          cfg = config.burrow.autoland;
          settings = {
            accounts = {
              steward = { login = "steward[bot]"; id = 2; };
              authors = map (a: a) cfg.authors;
            };
          };
        in {
          options.burrow.autoland.authors = lib.mkOption {
            type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
            default = [ ];
          };
          config = lib.mkIf cfg.enable {
            burrow.authors = [ settings.accounts.steward ];
          };
        }"#,
    ),
    (
        "modules/autoland/shadow.nix",
        r#"{ cfg, ledger, lib }:
        let
          review = {
            connector = { authors = ledger.reviewAuthors; };
            none = { authors = ledger.reviewAuthors; };
            machine = { authors = lib.optional (cfg.reviewer.account != null) cfg.reviewer.account; };
          };
        in review"#,
    ),
    (
        "modules/watchdog/degradations.nix",
        r#"inputs: { config, lib, pkgs, ... }:
        let
          cfg = config.burrow.watchdog.degradations;
          settings = pkgs.writeText "d.json" (builtins.toJSON {
            inherit (cfg) repos authors;
          });
        in {
          options.burrow.watchdog.degradations.authors = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = map (a: a.login) (config.burrow.autoland.authors or [ ]);
          };
          config = lib.mkIf cfg.enable {
            assertions = [{ assertion = cfg.authors != [ ]; }];
          };
        }"#,
    ),
];

#[test]
fn synthetic_repository_tree_passes_authors_once() {
    let dir = tempfile::tempdir().unwrap();
    for (rel, content) in SYNTHETIC_TREE {
        write_file(dir.path(), rel, content);
    }

    let report = check_tree(dir.path(), &Options::default()).unwrap();
    assert_eq!(report.files_checked, SYNTHETIC_TREE.len());
    assert!(
        report.findings.is_empty(),
        "unexpected authors-once findings:\n{}",
        report
            .findings
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn rejects_missing_canonical_option() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "modules/common.nix",
        "{ lib, ... }: { options.burrow.owner = lib.mkOption { default = \"sam\"; }; }",
    );
    let report = check_tree(dir.path(), &Options::default()).unwrap();
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].kind, Kind::MissingCanonicalOption);
}

#[test]
fn rejects_all_five_deleted_per_door_options_by_name() {
    let cases = [
        (
            "modules/probe.nix",
            "burrow.probe.authors",
            r#"{ config, lib, ... }: {
              options.burrow.probe.authors = lib.mkOption {
                type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
                default = [ ];
              };
            }"#,
        ),
        (
            "modules/proj.nix",
            "burrow.proj.inbox.authors",
            r#"{ config, lib, ... }: {
              options.burrow.proj.inbox.authors = lib.mkOption {
                type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
                default = [ ];
              };
            }"#,
        ),
        (
            "modules/proj.nix",
            "burrow.proj.engines.door.authors",
            r#"{ config, lib, ... }: {
              options.burrow.proj.engines.door.authors = lib.mkOption {
                type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
                default = [ ];
              };
            }"#,
        ),
        (
            "modules/ledger.nix",
            "burrow.ledger.door.authors",
            r#"{ config, lib, ... }: {
              options.burrow.ledger.door.authors = lib.mkOption {
                type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
                default = [ ];
              };
            }"#,
        ),
        (
            "modules/settings.nix",
            "burrow.settings.door.authors",
            r#"{ config, lib, ... }: {
              options.burrow.settings.door.authors = lib.mkOption {
                type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
                default = [ ];
              };
            }"#,
        ),
    ];

    for (file, expected_opt, src) in cases {
        let findings = check_nix(file, src);
        assert!(
            findings
                .iter()
                .any(|f| f.kind == Kind::DuplicateOption && f.detail.contains(expected_opt)),
            "{file}: expected DuplicateOption mentioning {expected_opt}, got {findings:?}"
        );
    }
}

#[test]
fn rejects_second_canonical_option_outside_common() {
    let findings = check_nix(
        "modules/other.nix",
        r#"{ lib, ... }: {
          options.burrow.authors = lib.mkOption {
            type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
            default = [ ];
          };
        }"#,
    );
    assert!(
        findings
            .iter()
            .any(|f| f.kind == Kind::DuplicateOption && f.detail.contains("burrow.authors")),
        "got {findings:?}"
    );
}

#[test]
fn rejects_repeated_canonical_declarations_in_common_nix() {
    // 1. Two direct `options.burrow.authors` declarations across imported modules in common.nix.
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "modules/common.nix",
        r#"inputs: {
          imports = [
            ({ lib, ... }: {
              options.burrow.authors = lib.mkOption {
                type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
                default = [ ];
              };
            })
            ({ lib, ... }: {
              options.burrow.authors = lib.mkOption {
                type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
                default = [ ];
              };
            })
          ];
        }"#,
    );
    let report = check_tree(dir.path(), &Options::default()).unwrap();
    assert!(
        report.findings.iter().any(|f| {
            f.path == "modules/common.nix"
                && f.kind == Kind::DuplicateOption
                && f.detail.contains("repeated declaration of burrow.authors")
                && f.detail.contains("first declared at line 4")
        }),
        "expected repeated canonical finding, got {:?}",
        report.findings
    );

    // 2. Quoted attribute alias (`"authors"`) and let-bound mkOption / helper alias in common.nix.
    let alias_cases = [
        (
            "quoted second declaration",
            r#"inputs: {
              imports = [
                ({ lib, ... }: { options.burrow.authors = lib.mkOption { default = [ ]; }; })
                ({ lib, ... }: { options.burrow."authors" = lib.mkOption { default = [ ]; }; })
              ];
            }"#,
        ),
        (
            "let-bound mkOption alias",
            r#"inputs: {
              imports = [
                ({ lib, ... }:
                let
                  authorsOpt = lib.mkOption { default = [ ]; };
                in {
                  options.burrow.authors = lib.mkOption { default = [ ]; };
                  options.burrow."authors" = authorsOpt;
                })
              ];
            }"#,
        ),
        (
            "helper call repeat",
            r#"inputs: {
              imports = [
                ({ lib, ... }: { options.burrow.authors = lib.mkOption { default = [ ]; }; })
                ({ lib, ... }: { options.burrow.authors = mkAuthorsOption lib; })
              ];
            }"#,
        ),
    ];
    for (label, src) in alias_cases {
        let findings = check_nix("modules/common.nix", src);
        assert!(
            findings.iter().any(|f| {
                f.kind == Kind::DuplicateOption
                    && f.detail.contains("repeated declaration of burrow.authors")
            }),
            "{label}: expected DuplicateOption, got {findings:?}"
        );
    }

    // 3. Repeated declaration of an exempted non-door option also fails.
    let repeated_exempt = check_nix(
        "modules/autoland.nix",
        r#"{ lib, ... }: {
          options.burrow.autoland.authors = lib.mkOption { default = [ ]; };
          options.burrow.autoland."authors" = lib.mkOption { default = [ ]; };
        }"#,
    );
    assert!(
        repeated_exempt.iter().any(|f| {
            f.kind == Kind::DuplicateOption
                && f.detail
                    .contains("repeated declaration of burrow.autoland.authors")
        }),
        "got {repeated_exempt:?}"
    );
}

#[test]
fn catches_quoted_commented_and_indirect_github_author_options() {
    let quoted = check_nix(
        "modules/door.nix",
        r#"{ lib, ... }: {
          options.burrow. /* comment */ "door" . "authors" = lib.mkOption {
            default = [ ];
          };
        }"#,
    );
    assert!(
        quoted
            .iter()
            .any(|f| f.kind == Kind::DuplicateOption && f.detail.contains("burrow.door.authors")),
        "got {quoted:?}"
    );

    let indirect_type = check_nix(
        "modules/door.nix",
        r#"{ lib, ... }:
        let
          whoType = import ../lib/github-author.nix { inherit lib; };
        in {
          options.burrow.door.who = lib.mkOption {
            type = lib.types.listOf whoType;
            default = [ ];
          };
        }"#,
    );
    assert!(
        indirect_type
            .iter()
            .any(|f| f.kind == Kind::DuplicateOption && f.detail.contains("burrow.door.who")),
        "got {indirect_type:?}"
    );

    let let_wrapped_option = check_nix(
        "modules/door.nix",
        r#"{ lib, ... }:
        let
          body = {
            options.burrow.door.authors = lib.mkOption {
              default = [ ];
            };
          };
        in body"#,
    );
    assert!(
        let_wrapped_option
            .iter()
            .any(|f| f.kind == Kind::DuplicateOption && f.detail.contains("burrow.door.authors")),
        "got {let_wrapped_option:?}"
    );

    // Mentioning github-author.nix only in prose description must not trigger.
    let doc_mention = check_nix(
        "modules/door.nix",
        r#"{ lib, ... }: {
          options.burrow.door.label = lib.mkOption {
            type = lib.types.str;
            default = "door";
            description = "See ../lib/github-author.nix and burrow.probe.authors history.";
          };
        }"#,
    );
    assert!(doc_mention.is_empty(), "unexpected: {doc_mention:?}");
}

#[test]
fn accepts_canonical_reads_and_rejects_non_canonical_reads() {
    let ok = check_nix(
        "modules/probe.nix",
        r#"{ config, lib, ... }:
        let
          cfg = config.burrow.probe;
          b = config.burrow;
          a = config.burrow.authors;
          inherit (config.burrow) authors;
          s1 = { inherit (cfg) repo label; inherit (config.burrow) authors; };
          s2 = { inherit (b) authors; };
          s3 = { authors = config.burrow.authors; };
          s4 = { authors = a; };
          s5 = { inherit authors; };
        in {
          config = lib.mkIf cfg.enable {
            assertions = [{ assertion = config.burrow.authors != [ ]; }];
            burrow.claude.referenceMd = "${lib.concatStringsSep " or " (map (x: x.login) config.burrow.authors)}";
          };
        }"#,
    );
    assert!(ok.is_empty(), "unexpected: {ok:?}");

    let bad_cases = [
        (
            "inherit from cfg",
            r#"{ config, ... }: let cfg = config.burrow.probe; in { s = { inherit (cfg) repo authors; }; }"#,
        ),
        (
            "inherit from cfg.door",
            r#"{ config, ... }: let cfg = config.burrow.ledger; in { s = { inherit (cfg.door) authors; }; }"#,
        ),
        (
            "explicit authors = cfg.authors",
            r#"{ config, ... }: let cfg = config.burrow.probe; in { s = { authors = cfg.authors; }; }"#,
        ),
        (
            "explicit hardcoded authors list",
            r#"{ config, ... }: { s = { authors = [ { login = "sam"; id = 1; } ]; }; }"#,
        ),
        (
            "bare inherit bound to cfg.authors",
            r#"{ config, ... }: let cfg = config.burrow.probe; inherit (cfg) authors; in { s = { inherit authors; }; }"#,
        ),
        (
            "interpolated cfg.door.authors",
            r#"{ config, lib, ... }: let cfg = config.burrow.ledger; in { txt = "${lib.concatStringsSep "," (map (a: a.login) cfg.door.authors)}"; }"#,
        ),
        (
            "attrByPath read of deleted option",
            r#"{ config, lib, ... }: { x = lib.attrByPath [ "burrow" "probe" "authors" ] [ ] config; }"#,
        ),
        (
            "cross-module read of autoland.authors",
            r#"{ config, ... }: { s = { authors = config.burrow.autoland.authors; }; }"#,
        ),
    ];

    for (label, src) in bad_cases {
        let findings = check_nix("modules/probe.nix", src);
        assert!(
            findings.iter().any(|f| f.kind == Kind::NonCanonicalRead),
            "{label}: expected NonCanonicalRead, got {findings:?}"
        );
    }
}

#[test]
fn exemptions_are_strictly_scoped_and_survive_let_with_assert() {
    // Scoped inherit in degradations.nix survives let/with/assert inside `settings`.
    let degradations_ok = check_nix(
        "modules/watchdog/degradations.nix",
        r#"{ config, lib, pkgs, ... }:
        let
          cfg = config.burrow.watchdog.degradations;
          settings = let x = 1; in with lib; assert x == 1; pkgs.writeText "d.json" (builtins.toJSON {
            inherit (cfg) repos authors;
          });
        in {
          options.burrow.watchdog.degradations.authors = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = map (a: a.login) (config.burrow.autoland.authors or [ ]);
          };
          config = { assertions = [{ assertion = cfg.authors != [ ]; }]; };
        }"#,
    );
    assert!(degradations_ok.is_empty(), "got {degradations_ok:?}");

    // Outside `settings`, `inherit (cfg) authors` in degradations.nix must fail!
    let degradations_leak = check_nix(
        "modules/watchdog/degradations.nix",
        r#"{ config, ... }:
        let
          cfg = config.burrow.watchdog.degradations;
          otherDoor = { inherit (cfg) authors; };
        in { }"#,
    );
    assert!(
        degradations_leak
            .iter()
            .any(|f| f.kind == Kind::NonCanonicalRead),
        "expected exemption not to leak outside settings, got {degradations_leak:?}"
    );

    // Outside `settings.accounts`, `authors = ...` in autoland.nix must fail!
    let autoland_leak = check_nix(
        "modules/autoland.nix",
        r#"{ config, ... }:
        let
          cfg = config.burrow.autoland;
          door = { authors = cfg.authors; };
        in { }"#,
    );
    assert!(
        autoland_leak
            .iter()
            .any(|f| f.kind == Kind::NonCanonicalRead),
        "expected exemption not to leak outside settings.accounts, got {autoland_leak:?}"
    );
}

#[test]
fn rejects_deleted_option_writes_and_allows_canonical_write() {
    let ok = check_nix(
        "modules/autoland.nix",
        r#"{ ... }: { config = { burrow.authors = [ settings.accounts.steward ]; }; }"#,
    );
    assert!(ok.is_empty(), "got {ok:?}");

    let bad = check_nix(
        "modules/autoland.nix",
        r#"{ ... }: { config = { burrow.proj.inbox.authors = [ settings.accounts.steward ]; }; }"#,
    );
    assert!(
        bad.iter().any(|f| {
            f.kind == Kind::DeletedOptionWrite && f.detail.contains("burrow.proj.inbox.authors")
        }),
        "got {bad:?}"
    );
}

#[test]
fn fails_closed_on_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "modules/common.nix", CANONICAL_COMMON);
    write_file(dir.path(), "outside.nix", "{ }");
    std::os::unix::fs::symlink(
        dir.path().join("outside.nix"),
        dir.path().join("modules/linked.nix"),
    )
    .unwrap();
    let err = check_tree(dir.path(), &Options::default()).unwrap_err();
    assert!(err.contains("symlink"), "got {err}");
}
