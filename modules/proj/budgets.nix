# Configurable per-session context, per-turn cost, and lifetime job cost
# ceilings enforced live for every proj job (human-opened included), plus
# optional host pricing assumptions for engines omitting measured USD cost.
{ lib, ... }:
{
  options.burrow.proj.budgets = {
    sessionContextTokens = lib.mkOption {
      type = lib.types.ints.positive;
      default = 200000;
      description = "Maximum single-request session context occupancy (tokens) enforced live for every job, human-opened included.";
    };
    turnCostUsd = lib.mkOption {
      type = lib.types.numbers.positive;
      default = 3.0;
      description = "Maximum USD spend for one turn, enforced live while the turn runs.";
    };
    jobCostUsd = lib.mkOption {
      type = lib.types.numbers.positive;
      default = 25.0;
      description = "Maximum lifetime USD spend for one job across turns, resumes, retries, and engine switches.";
    };
    unavailableTelemetry = lib.mkOption {
      type = lib.types.enum [
        "estimate"
        "stop"
        "token-only"
      ];
      default = "estimate";
      description = ''
        Explicit policy when an engine omits measured USD cost telemetry:
        `estimate` applies host-configured `budgets.pricing` assumptions
        (labelled as estimates, never measured money) and marks unpriced runs
        unavailable; `stop` fails closed on unpriced usage; `token-only`
        enforces context-token ceilings and flags unavailable cost telemetry.
      '';
    };
    pricing = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.submodule {
          options = {
            inputPerMillion = lib.mkOption {
              type = lib.types.numbers.nonnegative;
              default = 0.0;
              description = "Host-configured USD assumption per 1M input tokens.";
            };
            outputPerMillion = lib.mkOption {
              type = lib.types.numbers.nonnegative;
              default = 0.0;
              description = "Host-configured USD assumption per 1M output tokens.";
            };
            cacheReadPerMillion = lib.mkOption {
              type = lib.types.numbers.nonnegative;
              default = 0.0;
              description = "Host-configured USD assumption per 1M cache-read tokens.";
            };
            cacheWritePerMillion = lib.mkOption {
              type = lib.types.numbers.nonnegative;
              default = 0.0;
              description = "Host-configured USD assumption per 1M cache-write tokens.";
            };
          };
        }
      );
      default = { };
      description = ''
        Optional host-configured USD pricing assumptions keyed by model id,
        engine name, or `"default"` for estimating unpriced telemetry. Visible
        in budget reports and `proj probe usage` whenever applied.
      '';
    };
    reportRepo = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "owner/repo";
      description = ''
        Optional `OWNER/NAME` repository where planning-bug reports are filed
        for capped standalone jobs that have no source GitHub issue.
      '';
    };
  };
}
