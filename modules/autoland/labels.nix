# The labels the pipeline reads and puts on PRs (burrow.autoland.labels):
# each one's name, colour and description, the one place they're set.
# house-sync keeps them in every repo it keeps (burrow.house.labels, from
# `managed`). Part of burrow.autoland, which imports it.
{ config, lib, ... }:
let
  inherit (lib) mkOption types;
  github = import ../../lib/github-label.nix { inherit lib; };
  look = what: d: {
    color = mkOption {
      type = github.color;
      default = d.color;
      description = "The colour of ${what}.";
    };
    description =
      mkOption {
        type = github.text;
        default = d.description;
        description = "What ${what} says, in the repo's label list.";
      }
      // lib.optionalAttrs (d ? descriptionText) { defaultText = d.descriptionText; };
  };
  cfg = config.burrow.autoland.labels;
in
{
  options.burrow.autoland.labels = {
    hold = mkOption {
      type = types.str;
      default = "hold";
      description = ''
        A PR with this label is paused: its status goes back to pending and
        nothing merges it. For a wait on something else (another PR, a
        deploy); one that waits for you takes the owner label, which says
        so.
      '';
    };
    owner = mkOption {
      type = types.str;
      default = "needs-owner";
      description = "Marks a PR that waits for you; take it off to let conaryd's landing flow carry on.";
    };
    first = mkOption {
      type = types.str;
      default = "first";
      description = ''
        A PR with this label goes ahead of every PR without it in its repo's
        line for proofSlots, and the oldest first among those with it: for a
        fix the rest of the line waits on, opened after them. Conary's flow
        ranks it high too (priority_labels). Fixes that keep the pipeline
        moving get it by themselves: HOST-update's PR (burrow-update's
        train), cargo-follow's PRs in pipeline repos (crates/burrow-deps),
        and the PR a job run --first, --pipeline or --unstick opened and
        awaits (crates/burrow-proj/src/first.rs). A red default branch's fix
        goes first by its branch instead (redFixBranch).
      '';
    };
    batch = mkOption {
      type = types.str;
      default = "upstream batch";
      description = ''
        Renovate puts it on the one PR that moves every pin on a branch of a
        trusted owner's repo (burrow.updates.renovate.trustedOwners).
        Renovate only merges such a PR on a run that finds the branch quiet
        for half an hour, which a branch merged to all day never is, so
        conaryd's landing flow lands it, as it does Renovate's other PRs,
        once it's green and settled.
      '';
    };
    # The four above: each one's colour and description.
    about = lib.mapAttrs (key: look "the `${key}` label") {
      hold = {
        color = "fbca04";
        description = "Paused: conaryd's landing flow leaves this PR alone until the label comes off";
      };
      owner = {
        color = "b60205";
        description = "Waits for the owner's call; take the label off to let the landing flow carry on";
      };
      first = {
        color = "0e8a16";
        description = "Goes ahead of the PRs without it, in the line for the machine's checks and in landing";
      };
      batch = {
        color = "0366d6";
        description = "Renovate's batch of a trusted owner's branch pins, landed by conaryd once settled";
      };
    };
    # Where a PR is in the pipeline, at a glance: conaryd's landing flow puts
    # each stage's label on a PR at that stage (its stage_labels, rendered by
    # autoland/shadow.nix), and Renovate's stopUpdatingLabel is the train's
    # (updates/renovate.nix).
    waiting =
      lib.mapAttrs
        (stage: d: {
          name =
            mkOption {
              type = types.str;
              default = d.name;
              description = "The label on a PR at the `${stage}` stage.";
            }
            // lib.optionalAttrs (d ? defaultText) { inherit (d) defaultText; };
        } // look "the `${stage}` stage's label" ({ color = "c5def5"; } // d))
        {
          review = {
            name = "waiting: review";
            description = "Its reviewers, or an agent job judging it, are looking at this head";
          };
          fix = {
            name = "waiting: fix";
            description = "An agent job, or the session that opened it, fixes findings, red CI or a conflict";
          };
          ci = {
            name = "waiting: CI";
            description = "Reviewed clean; waits for its CI to finish";
          };
          proofSlot = {
            name = "waiting: proof slot";
            description = "Waits its turn for the machine's own checks (VM tests and the like)";
          };
          proof = {
            name = "waiting: machine checks";
            description = "The checks only the machine runs (VM tests and the like) are building or running";
          };
          releaseAge = {
            name = "waiting: release age";
            description = "Its updates are too new to take yet (the minimum release age); the status says until when";
          };
          train = {
            # Renovate's `stopUpdatingLabel` too (updates.nix): a push to a PR
            # in the train throws away the candidate it rides in, gate and all.
            name = "waiting: train";
            description = "In its merge train, which lands it; Renovate leaves it be";
          };
          merge = {
            name = "waiting: merge";
            description = "Settled and green: being merged by conaryd, GitHub or its dependency bot";
          };
          owner = {
            name = "waiting: ${config.burrow.owner}";
            defaultText = lib.literalExpression ''"waiting: ''${config.burrow.owner}"'';
            description = "Waits for ${config.burrow.owner}; conaryd's landing flow carries on once they act";
            descriptionText = lib.literalExpression ''"Waits for ''${config.burrow.owner}; ..."'';
            color = "b60205";
          };
          base = {
            name = "waiting: base branch";
            description = "Waits on its base: the PR it's stacked on, or CI on the red default branch it fixes";
          };
        };
    managed = mkOption {
      type = types.listOf github.label;
      readOnly = true;
      default =
        map (key: { name = cfg.${key}; inherit (cfg.about.${key}) color description; }) [ "hold" "owner" "first" "batch" ]
        ++ lib.mapAttrsToList (_: w: { inherit (w) name color description; }) cfg.waiting;
      defaultText = lib.literalMD "each label above, with its colour and description from `about` and `waiting`";
      description = ''
        Every label above as `{ name, color, description }`: what house-sync
        keeps in each repo when autoland is on (burrow.house.labels).
      '';
    };
  };
}
