//! Regression, mutation, positive, and CLI tests for `burrow-house role-policy`.

use std::fs;
use std::process::Command;

use burrow_house::policy::{self, Kind, Options};

fn kinds(findings: &[policy::Finding]) -> Vec<Kind> {
    findings.iter().map(|f| f.kind).collect()
}

/// Baseline ff6f622 item 1: hardcoded judge engine override in `resolve()`.
#[test]
fn rejects_baseline_item1_judge_engine_override() {
    let src = r#"
pub(crate) fn resolve(cfg: &Config, role: &str, repo: Option<&str>, pinned: Option<&str>) -> Result<Choice, String> {
    let mut engine = cfg.engine(role, repo)?;
    if role == "steward-judged" {
        engine = Engine::Claude;
    }
    cfg.choice(role, repo, engine)
}
"#;
    let found = policy::check_rust("crates/burrow-proj/src/engine/mod.rs", src);
    assert!(
        kinds(&found).contains(&Kind::RoleEngineOverride),
        "expected RoleEngineOverride, got {found:#?}"
    );
}

/// Baseline ff6f622 item 2: hardcoded fallback engine in `resolve()` and `Config::engine`.
#[test]
fn rejects_baseline_item2_fallback_engine_defaults() {
    let resolve_src = r#"
pub(crate) fn resolve(cfg: &Config, role: &str, repo: Option<&str>) -> Result<Choice, String> {
    let engine = cfg.engine_default(
        role,
        repo,
        if role == "planner" {
            Engine::Codex
        } else {
            Engine::Claude
        },
    )?;
    cfg.choice(role, repo, engine)
}
"#;
    let resolve_found = policy::check_rust("crates/burrow-proj/src/engine/mod.rs", resolve_src);
    assert!(
        kinds(&resolve_found).contains(&Kind::RoleEngineOverride),
        "expected RoleEngineOverride, got {resolve_found:#?}"
    );
    assert!(
        kinds(&resolve_found).contains(&Kind::FallbackEnginePin),
        "expected FallbackEnginePin, got {resolve_found:#?}"
    );

    let config_src = r#"
impl Config {
    pub fn engine(&self, role: &str, repo: Option<&str>) -> Result<Engine, String> {
        self.engine_default(role, repo, Engine::Claude)
    }
}
"#;
    let config_found = policy::check_rust("crates/burrow-proj/src/config.rs", config_src);
    assert!(
        kinds(&config_found).contains(&Kind::FallbackEnginePin),
        "expected FallbackEnginePin, got {config_found:#?}"
    );
}

/// Baseline ff6f622 item 3: hardcoded planner model requirement in `resolve()`.
#[test]
fn rejects_baseline_item3_planner_model_rule() {
    let src = r#"
pub(crate) fn resolve(cfg: &Config, role: &str, repo: Option<&str>) -> Result<Choice, String> {
    let choice = cfg.choice(role, repo, engine)?;
    if role == "planner" && choice.engine == Engine::Claude && choice.model.is_none() {
        return Err(
            "the planner role requires an explicit small model on Claude; its default is Codex"
                .into(),
        );
    }
    Ok(choice)
}
"#;
    let found = policy::check_rust("crates/burrow-proj/src/engine/mod.rs", src);
    assert!(
        kinds(&found).contains(&Kind::RoleModelOrEffortRule),
        "expected RoleModelOrEffortRule, got {found:#?}"
    );
}

/// Baseline item 4: tracked Nix review default and consumer machine effort pins.
#[test]
fn rejects_baseline_item4_tracked_nix_effort_pins() {
    let module_src = r#"
{ lib, ... }:
with lib;
{
  options.burrow.autoland = {
    reviewers = {
      codex = {
        effort = mkOption {
          type = types.enum [ "low" "medium" "high" "xhigh" ];
          default = "high";
          description = "How hard it thinks (`model_reasoning_effort`).";
        };
      };
    };
  };
}
"#;
    let mod_found = policy::check_nix("modules/autoland.nix", module_src);
    assert_eq!(
        kinds(&mod_found),
        vec![Kind::HardcodedEffortPin],
        "{mod_found:#?}"
    );

    let consumer_src = r#"
{ ... }:
{
  burrow = {
    claude = {
      enable = true;
      effort = "high";
    };
    autoland = {
      reviewers.codex = {
        enable = true;
        effort = "xhigh";
      };
    };
  };
}
"#;
    let consumer_found = policy::check_nix("modules/burrow.nix", consumer_src);
    assert_eq!(
        kinds(&consumer_found),
        vec![Kind::HardcodedEffortPin, Kind::HardcodedEffortPin],
        "{consumer_found:#?}"
    );
}

/// Mutation tests: equivalent new Rust pins outside declared settings.
#[test]
fn rejects_mutated_rust_pins() {
    let match_role_engine = r#"
fn pick(role: &str) -> &'static str {
    match role {
        "review" => "antigravity",
        _ => "claude",
    }
}
"#;
    assert!(
        kinds(&policy::check_rust(
            "crates/example/src/lib.rs",
            match_role_engine
        ))
        .contains(&Kind::RoleEngineOverride)
    );

    let matches_macro = r#"
fn pick(role: &str, engine: &mut String) {
    if matches!(role, "update" | "backup" | "firmware") {
        *engine = "claude".to_owned();
    }
}
"#;
    assert!(
        kinds(&policy::check_rust(
            "crates/example/src/lib.rs",
            matches_macro
        ))
        .contains(&Kind::RoleEngineOverride)
    );

    let role_fallback = r#"
fn engine_for(role: &str, map: &std::collections::BTreeMap<String, String>) -> String {
    map.get(role).cloned().unwrap_or_else(|| "claude".to_owned())
}
"#;
    assert!(
        kinds(&policy::check_rust(
            "crates/example/src/lib.rs",
            role_fallback
        ))
        .contains(&Kind::FallbackEnginePin)
    );

    let role_effort = r#"
fn tune(role: &str, choice: &mut Choice) {
    if role == "judge" {
        choice.effort = Some("xhigh".to_owned());
    }
}
"#;
    let role_effort_found = policy::check_rust("crates/example/src/lib.rs", role_effort);
    assert!(kinds(&role_effort_found).contains(&Kind::RoleModelOrEffortRule));
    assert!(kinds(&role_effort_found).contains(&Kind::HardcodedEffortPin));

    let consts_and_fields = r#"
const JUDGE_ENGINE: &str = "claude";
const DEFAULT_EFFORT: &str = "high";
const DEFAULT_MODEL: &str = "small-tier";
fn make(effort: Option<&str>, model: Option<&str>) -> Choice {
    let _e = effort.unwrap_or("medium");
    let _m = model.as_deref().unwrap_or("fast-tier");
    Choice {
        model: Some("pinned-tier".to_owned()),
        effort: Some("high".to_owned()),
    }
}
"#;
    let cf_found = policy::check_rust("crates/example/src/lib.rs", consts_and_fields);
    assert!(kinds(&cf_found).contains(&Kind::FallbackEnginePin));
    assert!(kinds(&cf_found).contains(&Kind::HardcodedEffortPin));
    assert!(kinds(&cf_found).contains(&Kind::HardcodedModelPin));

    let cli_and_env = r#"
fn build(cmd: &mut std::process::Command) {
    cmd.arg("--effort").arg("high");
    cmd.arg("--model").arg("small-tier");
    cmd.env("CLAUDE_CODE_EFFORT_LEVEL", "xhigh");
    let _cfg = "model_reasoning_effort=\"high\"";
}
"#;
    let cli_found = policy::check_rust("crates/example/src/lib.rs", cli_and_env);
    assert!(
        cli_found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedEffortPin)
            .count()
            >= 3,
        "{cli_found:#?}"
    );
    assert!(kinds(&cli_found).contains(&Kind::HardcodedModelPin));

    // Construct a synthetic concrete model identifier at runtime so this test
    // file itself carries no literal model names.
    let model_id = format!("{}-4", "claude");
    let with_model_id = format!("fn choose() -> &'static str {{ {model_id:?} }}\n");
    assert_eq!(
        kinds(&policy::check_rust(
            "crates/example/src/lib.rs",
            &with_model_id
        )),
        vec![Kind::HardcodedModelId]
    );
}

/// Mutation tests: equivalent new Nix pins outside declared settings.
#[test]
fn rejects_mutated_nix_pins() {
    let nix_mutations = r#"
{ lib, ... }:
{
  burrow.claude.effort = lib.mkDefault "high";
  burrow.claude.extraSettings = {
    effortLevel = "xhigh";
    model = "small-tier";
  };
  burrow.engines.antigravity = {
    defaultModel = "fast-tier";
    defaultEffort = lib.mkForce "medium";
  };
  burrow.proj.roles.judge = "claude";
  options.burrow.claude.plugin.defaultModel = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = "pinned-tier";
  };
  script = ''
    tool --effort high --model fast-tier
  '';
}
"#;
    let found = policy::check_nix("modules/custom.nix", nix_mutations);
    assert!(
        found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedEffortPin)
            .count()
            >= 4,
        "{found:#?}"
    );
    assert!(
        found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedModelPin)
            .count()
            >= 4,
        "{found:#?}"
    );
    assert!(
        kinds(&found).contains(&Kind::RoleEngineOverride),
        "{found:#?}"
    );

    let model_id = format!("{}-4", "claude");
    let nix_model_id = format!(
        "{{ pkgs, ... }}: {{ burrow.claude.plugin.models = [ {{ id = {model_id:?}; }} ]; }}\n"
    );
    assert_eq!(
        kinds(&policy::check_nix("modules/machine.nix", &nix_model_id)),
        vec![Kind::HardcodedModelId]
    );
}

/// Regression tests: custom plugin names outside built-ins are caught in both
/// Nix role routes and Rust role/fallback/constant pins.
#[test]
fn rejects_custom_plugin_names_in_nix_and_rust_role_routes() {
    let nix_custom = r#"
{ lib, ... }:
{
  burrow.proj.roles.judge.engine = "local-provider";
  burrow.proj.roles.planner = "custom-engine";
  burrow.proj.roles.fix = {
    engine = "custom-primary";
    over = [ { pct = 85; engine = "custom-backup"; } ];
  };
  options.burrow.proj.roles.review.engine = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = "custom-review";
  };
  # Unrelated non-AI roles map must not trigger.
  services.postgres.roles.app = "owner";
}
"#;
    let nix_found = policy::check_nix("modules/custom-roles.nix", nix_custom);
    assert_eq!(
        kinds(&nix_found),
        vec![Kind::RoleEngineOverride; 5],
        "{nix_found:#?}"
    );

    let rust_custom = r#"
const JUDGE_ENGINE: &str = "local-provider";
fn pick_engine(role: &str) -> &'static str {
    match role {
        "judge" => "local-provider",
        _ => "backup-provider",
    }
}
fn route_role(cfg: &Config, role: &str, repo: Option<&str>) -> String {
    let _ = cfg.engine_default(role, repo, "local-provider");
    cfg.map.get(role).cloned().unwrap_or_else(|| "local-provider".to_owned())
}
fn assign_engine(role: &str) -> &'static str {
    let engine = if role == "judge" {
        "local-provider"
    } else {
        "backup-provider"
    };
    engine
}
"#;
    let rust_found = policy::check_rust("crates/example/src/lib.rs", rust_custom);
    assert_eq!(
        rust_found
            .iter()
            .filter(|f| f.kind == Kind::RoleEngineOverride)
            .count(),
        2,
        "{rust_found:#?}"
    );
    assert_eq!(
        rust_found
            .iter()
            .filter(|f| f.kind == Kind::FallbackEnginePin)
            .count(),
        3,
        "{rust_found:#?}"
    );
}

/// Regression test (PRRT_kwDOVVCjV87AMQMC): valid engine plugin names like
/// "auto" or "default" are never exempted as placeholders in role routes.
#[test]
fn rejects_sentinel_named_plugins_in_role_routes() {
    let nix_sentinels = r#"
{ ... }:
{
  burrow.proj.roles.judge.engine = "auto";
  burrow.proj.roles.planner.engine = "default";
  burrow.proj.roles.fix.engine = "none";
  burrow.proj.roles.empty.engine = "";
  burrow.proj.roles.unset.engine = null;
}
"#;
    let nix_found = policy::check_nix("modules/sentinel-roles.nix", nix_sentinels);
    assert_eq!(
        kinds(&nix_found),
        vec![Kind::RoleEngineOverride; 3],
        "{nix_found:#?}"
    );

    let rust_sentinels = r#"
const JUDGE_ENGINE: &str = "auto";
fn pick_engine(role: &str) -> &'static str {
    match role {
        "judge" => "auto",
        _ => "default",
    }
}
"#;
    let rust_found = policy::check_rust("crates/example/src/lib.rs", rust_sentinels);
    assert!(kinds(&rust_found).contains(&Kind::FallbackEnginePin));
    assert!(kinds(&rust_found).contains(&Kind::RoleEngineOverride));
}

/// Regression test (PRRT_kwDOVVCjV87AMQMI): compound Nix RHS expressions
/// (`if/then/else`, `mkIf`, `mkDefault`, `let/in`, `or`) are inspected for
/// role engine, effort, and model pins without flagging condition strings.
#[test]
fn rejects_compound_nix_rhs_expressions_for_role_engine_model_and_effort() {
    let nix_compound = r#"
{ lib, cfg, ... }:
{
  burrow.proj.roles.judge.engine = if cfg.useLocal then "local-provider" else "claude";
  burrow.claude.effort = lib.mkDefault (if cfg.fast then "budget" else "high");
  burrow.engines.antigravity.defaultEffort = lib.mkIf cfg.enable "budget";
  burrow.engines.antigravity.defaultModel = let m = "fast-tier"; in m;
  burrow.claude.api.defaultEffort = cfg.override or "turbo";
  options.burrow.proj.roles.review.engine = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = if cfg.useLocal then "p1" else "p2";
  };
}
"#;
    let found = policy::check_nix("modules/compound.nix", nix_compound);
    assert_eq!(
        found
            .iter()
            .filter(|f| f.kind == Kind::RoleEngineOverride)
            .count(),
        4,
        "{found:#?}"
    );
    assert_eq!(
        found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedEffortPin)
            .count(),
        4,
        "{found:#?}"
    );
    assert_eq!(
        found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedModelPin)
            .count(),
        1,
        "{found:#?}"
    );

    // Condition literal in `if` must not trigger when value branches are variables/null.
    let nix_clean_cond = r#"
{ lib, cfg, ... }:
{
  burrow.claude.effort = if cfg.mode == "fast" then cfg.effort else null;
  burrow.engines.antigravity.defaultEffort = lib.mkIf (cfg.mode == "fast") cfg.defaultEffort;
}
"#;
    assert_eq!(
        policy::check_nix("modules/clean-cond.nix", nix_clean_cond),
        vec![]
    );
}

/// Regression test (PRRT_kwDOVVCjV87AMQMQ): arbitrary plugin-defined effort
/// labels (e.g. "budget", "turbo") are rejected in Rust fields, fallbacks,
/// constants, role matches, and Rust/Nix CLI/env strings.
#[test]
fn rejects_plugin_defined_effort_labels_in_rust_and_nix() {
    let rust_custom_effort = r#"
const DEFAULT_EFFORT: &str = "budget";
fn apply(choice: &mut Choice, fast: bool, effort: Option<&str>, cmd: &mut std::process::Command) {
    choice.effort = Some("budget".into());
    let _e = effort.unwrap_or("budget");
    choice.default_effort = if fast { Some("turbo".into()) } else { None };
    cmd.arg("--effort").arg("budget");
    let mut args: Vec<String> = Vec::new();
    args.extend(["--effort".into(), "budget".into()]);
    let _flag = "--effort=budget";
    cmd.env("CLAUDE_CODE_EFFORT_LEVEL", "budget");
}
fn effort_for(role: &str) -> Option<&'static str> {
    match role {
        "triage" => Some("budget"),
        _ => None,
    }
}
"#;
    let rust_found = policy::check_rust("crates/example/src/lib.rs", rust_custom_effort);
    assert!(
        rust_found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedEffortPin)
            .count()
            >= 8,
        "{rust_found:#?}"
    );
    assert!(
        kinds(&rust_found).contains(&Kind::RoleModelOrEffortRule),
        "{rust_found:#?}"
    );

    let nix_custom_effort = r#"
{ ... }:
{
  script = ''
    tool --effort budget
    CLAUDE_CODE_EFFORT_LEVEL=budget run
  '';
}
"#;
    let nix_found = policy::check_nix("modules/custom-effort.nix", nix_custom_effort);
    assert_eq!(
        kinds(&nix_found),
        vec![Kind::HardcodedEffortPin, Kind::HardcodedEffortPin],
        "{nix_found:#?}"
    );
}

/// Regression test (PRRT_kwDOVVCjV87AMcJ4): outer Nix `let` bindings (single,
/// transitive, nested, conditional, inherited, and attrset-selected) carry into
/// `in` expressions while respecting shadowing and cycles.
#[test]
fn rejects_outer_nix_let_bindings_for_effort_engine_and_model() {
    let nix_outer_let = r#"
{ cfg, ... }:
let
  pinned = "high";
  eng = "local-provider";
  m = "fast-tier";
  a = "budget";
  b = a;
  engine = "inherited-provider";
  opts = { eff = "turbo"; eng = "selected-provider"; };
in
let
  condEng = if cfg.useLocal then "p1" else "p2";
in
{
  burrow.claude.effort = pinned;
  burrow.proj.roles.judge.engine = eng;
  burrow.engines.antigravity.defaultModel = m;
  burrow.engines.antigravity.defaultEffort = b;
  burrow.proj.roles.planner.engine = condEng;
  burrow.proj.roles.fix = { inherit engine; };
  burrow.claude.api.defaultEffort = opts.eff;
  burrow.proj.roles.review.engine = opts.eng;
}
"#;
    let found = policy::check_nix("modules/outer-let.nix", nix_outer_let);
    assert_eq!(
        found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedEffortPin)
            .count(),
        3,
        "{found:#?}"
    );
    assert_eq!(
        found
            .iter()
            .filter(|f| f.kind == Kind::RoleEngineOverride)
            .count(),
        5,
        "{found:#?}"
    );
    assert_eq!(
        found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedModelPin)
            .count(),
        1,
        "{found:#?}"
    );

    // Shadowing an outer literal with a runtime option, or a self-cycle, stays clean.
    let nix_shadow_and_cycle = r#"
{ cfg, ... }:
let
  pinned = "high";
  loop = loop;
in
let
  pinned = cfg.effort;
in
{
  burrow.claude.effort = pinned;
  burrow.engines.antigravity.defaultEffort = loop;
}
"#;
    assert_eq!(
        policy::check_nix("modules/shadow-let.nix", nix_shadow_and_cycle),
        vec![]
    );
}

/// Regression test: Rust local `let` and `const` indirections into effort,
/// model, CLI flags, and role engine fallbacks are rejected while honoring
/// shadowing and function parameters.
#[test]
fn rejects_rust_let_and_const_indirection_pins() {
    let rust_indirect = r#"
const PINNED_ENG: &str = "local-provider";
fn apply(choice: &mut Choice, cmd: &mut std::process::Command) {
    let pinned = "budget";
    choice.effort = Some(pinned.into());
    let a = "fast-tier";
    let b = a;
    choice.model = Some(b.to_owned());
    let eff = "turbo";
    cmd.arg("--effort").arg(eff);
}
fn route_role(cfg: &Config, role: &str, repo: Option<&str>) -> String {
    let eng = "custom-fallback";
    let _ = cfg.engine_default(role, repo, eng);
    cfg.map.get(role).cloned().unwrap_or_else(|| PINNED_ENG.to_owned())
}
"#;
    let found = policy::check_rust("crates/example/src/lib.rs", rust_indirect);
    assert_eq!(
        found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedEffortPin)
            .count(),
        2,
        "{found:#?}"
    );
    assert_eq!(
        found
            .iter()
            .filter(|f| f.kind == Kind::HardcodedModelPin)
            .count(),
        1,
        "{found:#?}"
    );
    assert_eq!(
        found
            .iter()
            .filter(|f| f.kind == Kind::FallbackEnginePin)
            .count(),
        2,
        "{found:#?}"
    );

    // Shadowing a literal with a runtime parameter or cyclic binding stays clean.
    let rust_shadow = r#"
const PINNED: &str = "budget";
fn apply(choice: &mut Choice, runtime_val: &str) {
    let pinned = "budget";
    let pinned = runtime_val;
    choice.effort = Some(pinned.into());
}
fn param_shadows(choice: &mut Choice, PINNED: &str) {
    choice.effort = Some(PINNED.into());
}
"#;
    assert_eq!(
        policy::check_rust("crates/example/src/lib.rs", rust_shadow),
        vec![]
    );
}

/// Positive Rust cases: protocol dispatch and supported-value validation must pass.
#[test]
fn allows_legitimate_rust_dispatch_and_validation() {
    // 1. Engine protocol dispatch + CLI variable passthrough
    let dispatch = r#"
pub fn refused(engine: Engine, last: &Value) -> Option<String> {
    match engine {
        Engine::Claude => claude::refused(last),
        Engine::Codex => codex::refused(last),
    }
}
pub fn conversation_of(engine: &str) -> &str {
    match engine {
        "claude" | "claude-api" => "claude",
        other => other,
    }
}
pub fn build_args(model: Option<&str>, effort: Option<&str>) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(m) = model {
        args.extend(["--model".into(), m.to_owned()]);
    }
    if let Some(e) = effort {
        args.extend(["--effort".into(), e.to_owned()]);
    }
    args
}
"#;
    assert_eq!(
        policy::check_rust("crates/burrow-proj/src/engine/mod.rs", dispatch),
        vec![]
    );

    // 2. Supported-value validation
    let validation = r#"
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
pub enum Effort { Low, Medium, High, Xhigh, Max }
impl Effort {
    pub fn parse(v: &str) -> Option<Self> {
        match v {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}
fn effort_ok(effort: &str) -> bool {
    ["low", "medium", "high", "xhigh", "max"].contains(&effort)
}
"#;
    assert_eq!(
        policy::check_rust("crates/burrow-engine-antigravity/src/config.rs", validation),
        vec![]
    );
}

/// Positive Rust cases: historical pre-engine records, issue-priority defaults,
/// settings schema defaults, and test fixtures must pass.
#[test]
fn allows_legitimate_rust_history_defaults_and_tests() {
    // Historical pre-engine handoff record & legacy DEFAULT_ENGINE
    let history = r#"
pub const DEFAULT_ENGINE: &str = "claude";
fn engine_name_of(job: &Job, m: u64) -> String {
    read(&job.turn_file(&m.to_string(), TurnFile::Engine))
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "claude".to_owned())
}
"#;
    assert_eq!(
        policy::check_rust("crates/burrow-proj/src/engine/handoff.rs", history),
        vec![]
    );

    // 4. Issue-priority defaults, UI display labels, & non-engine role check (GitHub commenter)
    let triage = r#"
fn triage_priority(raw: Option<String>, role: &str, model: Option<&str>) -> String {
    let _display = model.unwrap_or("engine's own model");
    if role == "commenter" {
        return "low".into();
    }
    let _labels = ["priority: high", "priority: medium", "priority: low"];
    raw.filter(|s| matches!(s.as_str(), "high" | "medium" | "low"))
        .unwrap_or_else(|| "medium".into())
}
"#;
    assert_eq!(
        policy::check_rust("crates/burrow-proj/src/inbox/triage.rs", triage),
        vec![]
    );

    // 5. Settings schema declared defaults
    let schema = r##"
const DEFAULT_ROLE: &str = r#"{"*": {"engine": "claude"}}"#;
const DEFAULT_OFFERS: &str = r#"{"claude": {"models": [], "efforts": ["low", "medium", "high", "xhigh", "max"]}}"#;
"##;
    assert_eq!(
        policy::check_rust("crates/burrow-settings/src/schema.rs", schema),
        vec![]
    );

    // 6. Inline #[cfg(test)] and test files
    let inline_test = r#"
pub fn ok() {}

#[cfg(test)]
mod tests {
    fn helper(role: &str) -> &'static str {
        if role == "steward-judged" {
            return "claude";
        }
        "antigravity"
    }
}
"#;
    assert_eq!(
        policy::check_rust("crates/burrow-proj/src/engine/mod.rs", inline_test),
        vec![]
    );
    assert_eq!(
        policy::check_rust(
            "crates/burrow-proj/tests/fixture.rs",
            r#"const DEFAULT_EFFORT: &str = "high";"#,
        ),
        vec![]
    );
}

/// Positive Nix cases: null-default options, examples, enums, runtime variable
/// passthrough, non-AI hardware attributes, and dotdir tmpfiles rules must pass.
#[test]
fn allows_legitimate_nix_options_passthrough_and_non_ai_attrs() {
    let clean_nix = r#"
{ lib, config, ... }:
let
  cfg = config.burrow.claude;
  efforts = [ "low" "medium" "high" "xhigh" "max" ];
in
{
  options.burrow = {
    claude.effort = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum [ "low" "medium" "high" "xhigh" ]);
      default = null;
      example = "high";
      description = "Passed as effortLevel; null leaves the engine default.";
    };
    engines.antigravity = {
      defaultModel = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Model identifier accepted by `antigravity --model`.";
      };
      defaultEffort = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum efforts);
        default = null;
      };
    };
    ledger.reviewAdapter = lib.mkOption {
      type = lib.types.enum [ "codex" "conary" ];
      default = "codex";
    };
  };
  config = {
    burrow.agents.defaultEngine = lib.mkDefault "claude";
    burrow.autoland.plugins.judge.role = "judge";
    burrow.proj.inbox.triage.drain = "claude";
    managed = lib.optionalAttrs (cfg.effort != null) {
      effortLevel = cfg.effort;
    };
    pluginCfg = {
      default_model = cfg.defaultModel;
      default_effort = cfg.defaultEffort;
    };
    hardware.sound.model = "alc295";
  };
}
"#;
    assert_eq!(policy::check_nix("modules/clean.nix", clean_nix), vec![]);

    // Dotfile tmpfiles rule with octal mode beside a dot-prefixed engine dir.
    let tmpfiles = format!(
        "{{ ... }}: {{ systemd.tmpfiles.rules = [ \"d ${{home}}/.{} {} dev users -\" ]; }}\n",
        "gemini", "0755"
    );
    assert_eq!(policy::check_nix("modules/tmpfiles.nix", &tmpfiles), vec![]);
}

/// CLI test: consumer flake invocation, test-path exclusion, and fail-closed errors.
#[test]
fn cli_checks_consumer_nix_tree_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("modules")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(
        root.join("modules/machine.nix"),
        "{ ... }: { burrow.claude.enable = true; }\n",
    )
    .unwrap();
    // Test fixtures under tests/ may pin fixture models/efforts.
    fs::write(
        root.join("tests/engines.nix"),
        "{ ... }: { routing.models.x.effort = \"high\"; }\n",
    )
    .unwrap();

    let bin = burrow_test::program!("burrow-house");
    let ok = Command::new(bin)
        .args(["role-policy", "--scan", ".", "--test-path", "tests"])
        .arg(root)
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ok.stdout).contains("1 files checked"),
        "{}",
        String::from_utf8_lossy(&ok.stdout)
    );

    // Adding a tracked effort pin under modules/ fails the CLI check.
    fs::write(
        root.join("modules/machine.nix"),
        "{ ... }: { burrow.claude.effort = \"high\"; }\n",
    )
    .unwrap();
    let bad = Command::new(bin)
        .args(["role-policy", "--scan", ".", "--test-path", "tests"])
        .arg(root)
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("modules/machine.nix:1:"), "{stderr}");
    assert!(stderr.contains("hardcoded-effort-pin"), "{stderr}");

    // Missing scan path or empty directory fails closed.
    let empty = tempfile::tempdir().unwrap();
    let empty_out = Command::new(bin)
        .args(["role-policy", "--scan", "."])
        .arg(empty.path())
        .output()
        .unwrap();
    assert!(!empty_out.status.success());
    assert!(
        String::from_utf8_lossy(&empty_out.stderr).contains("no .rs or .nix files"),
        "{}",
        String::from_utf8_lossy(&empty_out.stderr)
    );
}

/// Workspace check: all Rust crates under `crates/` must pass `role-policy`.
#[test]
fn workspace_crates_have_no_undeclared_role_policy_pins() {
    let root = burrow_test::manifest_dir!().join("../..");
    let options = Options {
        paths: vec!["crates".into()],
        test_paths: vec!["tests".into()],
    };
    let report = policy::check_tree(&root, &options).unwrap();
    assert!(report.files_checked > 0);
    assert_eq!(
        report.findings,
        vec![],
        "unexpected role-policy violations in crates/:\n{}",
        report
            .findings
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// Regression: Nix `inherit (src) ...;` aliases in `let` and attrsets must resolve
/// through `src` (including nested/inline attrsets, shadowing, and cycle guards).
#[test]
fn rejects_nix_sourced_inherit_bindings_and_guards_cycles() {
    let let_inherit = r#"
{ ... }:
let
  pins = { x = "budget"; };
  inherit (pins) x;
in {
  burrow.claude.effort = x;
}
"#;
    let f = policy::check_nix("modules/let_inherit.nix", let_inherit);
    assert!(
        f.iter().any(|x| x.kind == Kind::HardcodedEffortPin),
        "expected effort pin via sourced let inherit, got: {f:?}"
    );

    let nested_and_inline = r#"
{ ... }:
let
  inherit (pins.nested) x;
  pins = { nested.x = "budget"; };
  inherit ({ y = "custom-engine"; }) y;
in {
  burrow.claude.effort = x;
  services.burrow.roles.judge = y;
}
"#;
    let f2 = policy::check_nix("modules/nested_inline.nix", nested_and_inline);
    assert!(
        f2.iter().any(|x| x.kind == Kind::HardcodedEffortPin),
        "expected effort pin via nested sourced inherit, got: {f2:?}"
    );
    assert!(
        f2.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected role engine pin via inline sourced inherit, got: {f2:?}"
    );

    let attrset_inherit = r#"
{ ... }:
let
  pins = { judge = "custom-engine"; };
in {
  services.burrow.roles = {
    inherit (pins) judge;
  };
}
"#;
    let f3 = policy::check_nix("modules/attr_inherit.nix", attrset_inherit);
    assert!(
        f3.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected role engine pin via attrset sourced inherit, got: {f3:?}"
    );

    // Shadowing an outer literal with an opaque runtime source must stay clean.
    let shadowed = r#"
{ config, ... }:
let
  x = "budget";
in
let
  inherit (config.runtime) x;
in {
  burrow.claude.effort = x;
}
"#;
    assert_eq!(policy::check_nix("modules/shadowed.nix", shadowed), vec![]);

    // Cyclic sourced inherits must terminate cleanly without findings.
    let cyclic = r#"
{ ... }:
let
  a = { inherit (b) x; };
  b = { inherit (a) x; };
  inherit (a) x;
in {
  burrow.claude.effort = x;
}
"#;
    assert_eq!(policy::check_nix("modules/cyclic.nix", cyclic), vec![]);
}

/// Regression: neutral-named local helpers returning custom effort labels must
/// be caught at policy-sensitive call sites (direct, `let`, method, and CLI).
#[test]
fn rejects_neutral_helper_calls_for_custom_effort() {
    let effort_direct_and_let = r#"
fn label_for(role: &str) -> Option<String> {
    match role {
        "judge" => Some("budget".into()),
        _ => None,
    }
}
fn build(role: &str, choice: &mut Choice) {
    choice.effort = label_for(role);
    let e = label_for(role);
    choice.effort = e;
}
"#;
    let f = policy::check_rust("src/effort_helper.rs", effort_direct_and_let);
    assert_eq!(
        f.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count(),
        2,
        "expected both direct and let-bound helper effort pins, got: {f:?}"
    );

    let method_and_cli = r#"
impl Dispatcher {
    fn tag(&self, role: &str) -> Option<String> {
        if role == "judge" {
            return Some("budget".into());
        }
        None
    }
    fn run(&self, role: &str, choice: &mut Choice, cmd: &mut Command) {
        choice.effort = self.tag(role);
        cmd.arg("--effort").arg(self.tag(role));
    }
}
"#;
    let f2 = policy::check_rust("src/method_cli.rs", method_and_cli);
    assert_eq!(
        f2.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count(),
        2,
        "expected method and CLI effort pins, got: {f2:?}"
    );
}

/// Regression: neutral-named local helpers returning custom model or engine
/// values are caught symmetrically, while cyclic and dynamic helpers stay clean.
#[test]
fn rejects_neutral_helper_calls_for_model_and_engine_and_guards_cycles() {
    let model_and_engine = r#"
fn custom_tag(role: &str) -> Option<String> {
    match role {
        "judge" => Some("custom-tier".into()),
        _ => None,
    }
}
fn kind_tag(role: &str) -> String {
    match role {
        "judge" => "custom-engine".into(),
        _ => "other-engine".into(),
    }
}
fn wire(role: &str, cfg: &Config, choice: &mut Choice) {
    let m = custom_tag(role);
    choice.model = m;
    let eng = kind_tag(role);
    choice.engine = eng;
    let _ = cfg.engine_default(role, None, kind_tag(role));
}
"#;
    let f3 = policy::check_rust("src/model_engine.rs", model_and_engine);
    assert!(
        f3.iter().any(|x| x.kind == Kind::HardcodedModelPin),
        "expected model pin via neutral helper, got: {f3:?}"
    );
    assert!(
        f3.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected engine override via neutral helper, got: {f3:?}"
    );
    assert!(
        f3.iter().any(|x| x.kind == Kind::FallbackEnginePin),
        "expected engine_default fallback pin via neutral helper, got: {f3:?}"
    );

    // Self-recursive and dynamic helpers must terminate cleanly with zero findings.
    let clean = r#"
fn rec(role: &str) -> Option<String> {
    rec(role)
}
fn from_cfg(cfg: &Config, role: &str) -> Result<Option<String>, String> {
    if role.is_empty() {
        return Err("missing role".into());
    }
    Ok(cfg.roles.get(role).and_then(|r| r.effort.clone()))
}
fn wire_clean(cfg: &Config, role: &str, choice: &mut Choice) -> Result<(), String> {
    choice.effort = rec(role);
    choice.effort = from_cfg(cfg, role)?;
    Ok(())
}
"#;
    assert_eq!(policy::check_rust("src/clean_helpers.rs", clean), vec![]);
}

/// Regression: symlinked source files, symlinked directories, and broken
/// symlinks under a scan root must fail closed, while ignored `result*` and
/// `tests/` symlinks stay allowed.
#[cfg(unix)]
#[test]
fn fails_closed_on_symlinked_sources_and_directories() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let outside_nix = outside.path().join("pinned.nix");
    let outside_rs = outside.path().join("pinned.rs");
    let outside_dir = outside.path().join("extra");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(
        &outside_nix,
        "{ ... }: { burrow.claude.effort = \"high\"; }\n",
    )
    .unwrap();
    fs::write(&outside_rs, "const JUDGE_ENGINE: &str = \"claude\";\n").unwrap();
    fs::write(
        outside_dir.join("mod.nix"),
        "{ ... }: { burrow.claude.effort = \"high\"; }\n",
    )
    .unwrap();

    let opts = Options {
        paths: vec![".".into()],
        test_paths: vec!["tests".into()],
    };

    // 1. Symlinked .nix file beside a clean regular file must fail closed.
    let dir1 = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir1.path().join("modules")).unwrap();
    fs::write(dir1.path().join("modules/clean.nix"), "{ ... }: {}\n").unwrap();
    symlink(&outside_nix, dir1.path().join("modules/linked.nix")).unwrap();
    let err1 = policy::check_tree(dir1.path(), &opts).unwrap_err();
    assert!(err1.contains("symlinked source file"), "{err1}");

    // 2. Symlinked .rs file must fail closed.
    let dir2 = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir2.path().join("src")).unwrap();
    fs::write(dir2.path().join("src/clean.rs"), "pub fn ok() {}\n").unwrap();
    symlink(&outside_rs, dir2.path().join("src/linked.rs")).unwrap();
    let err2 = policy::check_tree(dir2.path(), &opts).unwrap_err();
    assert!(err2.contains("symlinked source file"), "{err2}");

    // 3. Symlinked directory under scan root must fail closed.
    let dir3 = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir3.path().join("modules")).unwrap();
    fs::write(dir3.path().join("modules/clean.nix"), "{ ... }: {}\n").unwrap();
    symlink(&outside_dir, dir3.path().join("modules/extra")).unwrap();
    let err3 = policy::check_tree(dir3.path(), &opts).unwrap_err();
    assert!(err3.contains("symlinked directory"), "{err3}");

    // 4. Broken symlink under scan root must fail closed.
    let dir4 = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir4.path().join("modules")).unwrap();
    fs::write(dir4.path().join("modules/clean.nix"), "{ ... }: {}\n").unwrap();
    symlink(
        outside.path().join("missing.nix"),
        dir4.path().join("modules/broken.nix"),
    )
    .unwrap();
    let err4 = policy::check_tree(dir4.path(), &opts).unwrap_err();
    assert!(err4.contains("broken symlink"), "{err4}");

    // 5. Ignored `result` symlink at root and symlinks inside `tests/` stay ok.
    let dir5 = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir5.path().join("modules")).unwrap();
    fs::create_dir_all(dir5.path().join("tests")).unwrap();
    fs::write(dir5.path().join("modules/clean.nix"), "{ ... }: {}\n").unwrap();
    symlink(&outside_dir, dir5.path().join("result")).unwrap();
    symlink(&outside_nix, dir5.path().join("tests/linked.nix")).unwrap();
    let ok = policy::check_tree(dir5.path(), &opts).unwrap();
    assert_eq!(ok.files_checked, 1);
    assert_eq!(ok.findings, vec![]);
}

/// Regression: Nix interpolated strings (`"..."` and `''...''`) and `+`
/// concatenation in policy targets must resolve inner expressions while
/// allowing clean dynamic config passthrough.
#[test]
fn rejects_nix_interpolated_string_pins_and_allows_dynamic_passthrough() {
    let bad = r#"
{ cfg, ... }:
let
  tier = "fast-tier";
  pins = { e = "budget"; };
  inherit (pins) e;
in {
  burrow.proj.roles.judge.engine = "${"local-provider"}";
  burrow.proj.roles.review.engine = "local" + "-provider";
  burrow.claude.effort = ''${"budget"}'';
  burrow.engines.antigravity.defaultModel = "${tier}";
  burrow.engines.antigravity.defaultEffort = "${e}";
  burrow.claude.api.defaultEffort = "${cfg.prefix}-high";
  script = "tool --effort ${"budget"}";
}
"#;
    let f = policy::check_nix("modules/interp.nix", bad);
    assert!(
        f.iter()
            .filter(|x| x.kind == Kind::RoleEngineOverride)
            .count()
            >= 2,
        "expected role engine pins via interpolation and concat, got: {f:?}"
    );
    assert!(
        f.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count()
            >= 4,
        "expected effort pins via indented/let/suffix/flag interpolation, got: {f:?}"
    );
    assert!(
        f.iter().any(|x| x.kind == Kind::HardcodedModelPin),
        "expected model pin via interpolated let binding, got: {f:?}"
    );

    let clean = r#"
{ cfg, ... }: {
  burrow.claude.effort = "${cfg.effort}";
  burrow.engines.antigravity.defaultModel = ''
    ${cfg.defaultModel}
  '';
  burrow.proj.roles.judge.engine = "${cfg.prefix}-${cfg.suffix}";
  script = "tool --effort ${cfg.effort} --model ${cfg.model}";
}
"#;
    assert_eq!(policy::check_nix("modules/clean_interp.nix", clean), vec![]);
}

/// Regression: Rust role branching (`match` and `if`) must be detected
/// regardless of the local scrutinee/variable name (`task`, `kind`, etc.),
/// while legitimate engine parsers and engine dispatch stay clean.
#[test]
fn rejects_role_match_and_if_with_arbitrary_scrutinee_names() {
    let bad = r#"
fn pick(task: &str) -> Engine {
    match task {
        "judge" => Engine::Claude,
        _ => Engine::Codex,
    }
}
fn select_kind(kind: &str) -> Engine {
    match kind {
        "custom-role-xyz" => Engine::Claude,
        _ => Engine::Codex,
    }
}
fn route_if(task: &str) -> Engine {
    if task == "judge" { Engine::Claude } else { Engine::Codex }
}
fn route_custom_if(kind: &str) -> Engine {
    if kind == "custom-role" { Engine::Claude } else { Engine::Codex }
}
fn route_enum(kind: Role) -> Engine {
    match kind {
        Role::Judge => Engine::Claude,
        _ => Engine::Codex,
    }
}
fn label_for(task: &str) -> String {
    match task {
        "judge" => "custom-engine".into(),
        _ => "other-engine".into(),
    }
}
fn wire(task: &str, choice: &mut Choice) {
    choice.engine = label_for(task);
}
fn effort_for(kind: &str) -> Option<&'static str> {
    match kind {
        "judge" => Some("budget"),
        _ => None,
    }
}
"#;
    let f = policy::check_rust("src/aliases.rs", bad);
    assert_eq!(
        f.iter()
            .filter(|x| x.kind == Kind::RoleEngineOverride)
            .count(),
        6,
        "expected 6 role engine overrides across arbitrary scrutinee names, got: {f:?}"
    );
    assert_eq!(
        f.iter()
            .filter(|x| x.kind == Kind::RoleModelOrEffortRule)
            .count(),
        1,
        "expected role effort rule for `match kind`, got: {f:?}"
    );

    let clean = r#"
impl Engine {
    fn parse(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "claude" => Ok(Engine::Claude),
            "codex" => Ok(Engine::Codex),
            _ => Err("unknown engine"),
        }
    }
}
fn dispatch(engine: &str) -> &'static str {
    match engine {
        "claude" => "cli-a",
        "codex" => "cli-b",
        _ => "other",
    }
}
"#;
    assert_eq!(policy::check_rust("src/clean_parser.rs", clean), vec![]);
}

/// Regression: Nix scalar policy targets must fail closed on string-building
/// function calls (`builtins.concatStringsSep`, `lib.concatStrings`, `toLower`),
/// inline lambda applications, `with` expressions, attrset merges `//`, and
/// local lambdas passing or returning literals, while allowing clean passthrough
/// lambdas and role submodule records.
#[test]
fn fails_closed_on_nix_function_calls_lambdas_with_and_merges_in_policy_targets() {
    let bad = r#"
{ lib, cfg, ... }:
let
  id = x: x;
  constEffort = _: "budget";
in {
  burrow.proj.roles.judge.engine = builtins.concatStringsSep "" [ "local" "-provider" ];
  burrow.proj.roles.review.engine = lib.concatStrings [ "local" "-provider" ];
  burrow.proj.roles.fix.engine = ({ a = "x"; } // { b = "local-provider"; }).b;
  burrow.claude.effort = ((x: x) "budget");
  burrow.engines.antigravity.defaultModel = with { x = "fast-tier"; }; x;
  burrow.engines.antigravity.defaultEffort = lib.toLower "BUDGET";
  burrow.claude.api.defaultEffort = id "budget";
  burrow.claude.api.defaultModel = constEffort cfg;
}
"#;
    let f = policy::check_nix("modules/obfuscated.nix", bad);
    assert_eq!(
        f.iter()
            .filter(|x| x.kind == Kind::RoleEngineOverride)
            .count(),
        3,
        "expected 3 role engine failures (concatStringsSep, concatStrings, // merge), got: {f:?}"
    );
    assert_eq!(
        f.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count(),
        3,
        "expected 3 effort failures (inline lambda, toLower, local lambda arg), got: {f:?}"
    );
    assert_eq!(
        f.iter()
            .filter(|x| x.kind == Kind::HardcodedModelPin)
            .count(),
        2,
        "expected 2 model failures (with expr, const local lambda), got: {f:?}"
    );

    let clean = r#"
{ lib, cfg, defaultEffort, ... }:
let
  resolveEffort = { defaultEffort }:
    if defaultEffort != null then defaultEffort else cfg.effort;
in {
  burrow.claude.api.defaultEffort = resolveEffort { inherit defaultEffort; };
  burrow.proj.roles.judge = {
    engine = cfg.judgeEngine;
  };
  script = "tool --effort ${lib.escapeShellArg cfg.effort}";
}
"#;
    assert_eq!(
        policy::check_nix("modules/clean_passthrough_lambda.nix", clean),
        vec![]
    );
}

/// Regression: Rust static string builders (`concat!`, `format!`, `[...].concat()`,
/// `[...].join(...)`, `.to_lowercase()`, `.replace(...)`) in policy-target RHS
/// positions must be caught while dynamic formatting/transforms stay clean.
#[test]
fn rejects_rust_static_string_builders_and_allows_dynamic_formatting() {
    let bad = r#"
fn build(role: &str, choice: &mut Choice) {
    choice.effort = Some(concat!("bud", "get").into());
    choice.effort = Some(format!("{}{}", "bud", "get"));
    choice.effort = Some("BUDGET".to_lowercase());
    choice.effort = Some("audget".replace("a", "b"));
    choice.model = Some(["fast", "tier"].join("-"));
    choice.engine = ["local", "-provider"].concat();
}
"#;
    let f = policy::check_rust("src/builders.rs", bad);
    assert_eq!(
        f.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count(),
        4,
        "expected 4 effort builder pins, got: {f:?}"
    );
    assert_eq!(
        f.iter()
            .filter(|x| x.kind == Kind::HardcodedModelPin)
            .count(),
        1,
        "expected 1 model builder pin, got: {f:?}"
    );
    assert_eq!(
        f.iter()
            .filter(|x| x.kind == Kind::RoleEngineOverride)
            .count(),
        1,
        "expected 1 engine builder override, got: {f:?}"
    );

    let clean = r#"
fn build(role: &str, cfg: &Config, a: &str, b: &str, choice: &mut Choice) {
    let _ = role;
    choice.effort = Some(format!("{}", cfg.effort));
    choice.model = Some(cfg.model.to_lowercase());
    choice.effort = Some(cfg.effort.replace("_", "-"));
    choice.engine = [a, b].join("-");
}
"#;
    assert_eq!(policy::check_rust("src/clean_builders.rs", clean), vec![]);
}

/// Regression: dynamic Nix attrpaths (`${role}`, `"${attr}"`, `${"burrow"}`,
/// `${"claude"}`) and computed policy attrsets (`builtins.listToAttrs`,
/// `lib.genAttrs`) must preserve path context and fail closed, while clean
/// non-AI dynamic attrpaths and dynamic `roles = cfg.roles` passthrough pass.
#[test]
fn fails_closed_on_dynamic_nix_attrpaths_and_computed_policy_attrsets() {
    let bad = r#"
{ lib, role, attr, field, ... }: {
  burrow.proj.roles.${role}.engine = "local-provider";
  burrow.proj.roles.judge.${attr} = "local-provider";
  ${"burrow"}.proj.roles.judge.engine = "local-provider";
  burrow.${"claude"}.effort = "budget";
  burrow.claude.${field} = "budget";
  burrow.proj.roles = builtins.listToAttrs [
    { name = "judge"; value = { engine = "local-provider"; }; }
  ];
  burrow.proj.roles = lib.genAttrs [ "judge" ] (_: { engine = "local-provider"; });
  burrow.claude = builtins.listToAttrs [ { name = "effort"; value = "budget"; } ];
}
"#;
    let f = policy::check_nix("modules/dynamic_paths.nix", bad);
    for (line, expected_kind, label) in [
        (3, Kind::RoleEngineOverride, "roles.${role}.engine"),
        (4, Kind::RoleEngineOverride, "roles.judge.${attr}"),
        (
            5,
            Kind::RoleEngineOverride,
            "${\"burrow\"}.proj.roles.judge.engine",
        ),
        (6, Kind::HardcodedEffortPin, "burrow.${\"claude\"}.effort"),
        (7, Kind::HardcodedEffortPin, "burrow.claude.${field}"),
        (8, Kind::RoleEngineOverride, "roles = builtins.listToAttrs"),
        (11, Kind::RoleEngineOverride, "roles = lib.genAttrs"),
        (
            12,
            Kind::RoleEngineOverride,
            "claude = builtins.listToAttrs",
        ),
    ] {
        assert!(
            f.iter().any(|x| x.line == line && x.kind == expected_kind),
            "missing expected {expected_kind} on line {line} ({label}), got: {f:?}"
        );
    }

    let clean = r#"
{ lib, cfg, account, runner, tool, stateDir, ... }: {
  burrow.proj.roles = cfg.roles;
  systemd.user.services."${account}" = {
    description = "browser";
  };
  systemd.tmpfiles.settings.burrow = {
    "${stateDir}/autoland" = { d = { mode = "0755"; }; };
  };
  environment.etc."${runner}".source = lib.getExe tool;
}
"#;
    assert_eq!(
        policy::check_nix("modules/clean_dynamic_paths.nix", clean),
        vec![]
    );
}

/// Regression: dot-prefixed `.nix` / `.rs` source files and dot-prefixed
/// subdirectories must be scanned rather than skipped, while explicit VCS/build
/// metadata directories (`.git`, `.direnv`, `target`) stay ignored.
#[test]
fn scans_dot_prefixed_source_files_and_subdirs_while_ignoring_metadata_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("modules/.hidden")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".direnv")).unwrap();
    fs::create_dir_all(root.join("target")).unwrap();

    fs::write(
        root.join("modules/.roles.nix"),
        "{ ... }: { burrow.proj.roles.judge.engine = \"local-provider\"; }\n",
    )
    .unwrap();
    fs::write(
        root.join("modules/.hidden/roles.nix"),
        "{ ... }: { burrow.claude.effort = \"budget\"; }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/.pinned.rs"),
        "const JUDGE_ENGINE: &str = \"local-provider\";\n",
    )
    .unwrap();
    // Metadata dirs must remain ignored.
    fs::write(
        root.join(".git/ignored.nix"),
        "{ ... }: { burrow.claude.effort = \"high\"; }\n",
    )
    .unwrap();
    fs::write(
        root.join(".direnv/ignored.nix"),
        "{ ... }: { burrow.claude.effort = \"high\"; }\n",
    )
    .unwrap();
    fs::write(
        root.join("target/ignored.rs"),
        "const JUDGE_ENGINE: &str = \"claude\";\n",
    )
    .unwrap();

    let opts = Options {
        paths: vec![".".into()],
        test_paths: vec!["tests".into()],
    };
    let report = policy::check_tree(root, &opts).unwrap();
    assert_eq!(report.files_checked, 3, "findings={:?}", report.findings);
    for (expected_path, expected_kind) in [
        ("modules/.roles.nix", Kind::RoleEngineOverride),
        ("modules/.hidden/roles.nix", Kind::HardcodedEffortPin),
        ("src/.pinned.rs", Kind::FallbackEnginePin),
    ] {
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.path == expected_path && f.kind == expected_kind),
            "expected {expected_kind} in {expected_path}, got: {:?}",
            report.findings
        );
    }
}

/// Regression: hitting the expression/lexer depth limit in Nix or Rust policy
/// targets must fail closed rather than silently reporting clean.
#[test]
fn fails_closed_when_policy_evaluation_hits_depth_limit() {
    let mut deep_if = "\"local-provider\"".to_owned();
    for _ in 0..18 {
        deep_if = format!("(if cond then null else {deep_if})");
    }
    let nix_deep_if =
        format!("{{ cond, ... }}: {{ burrow.proj.roles.judge.engine = {deep_if}; }}\n");
    let f1 = policy::check_nix("modules/deep_if.nix", &nix_deep_if);
    assert!(
        f1.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected fail-closed role engine finding on 18 nested ifs, got: {f1:?}"
    );

    let mut deep_interp = "\"budget\"".to_owned();
    for _ in 0..18 {
        deep_interp = format!("\"${{{deep_interp}}}\"");
    }
    let nix_deep_interp = format!("{{ ... }}: {{ burrow.claude.effort = {deep_interp}; }}\n");
    let f2 = policy::check_nix("modules/deep_interp.nix", &nix_deep_interp);
    assert!(
        f2.iter().any(|x| x.kind == Kind::HardcodedEffortPin),
        "expected fail-closed effort finding on 18 nested interpolations, got: {f2:?}"
    );

    let mut rust_deep = "Some(\"budget\".into())".to_owned();
    for _ in 0..18 {
        rust_deep = format!("if c {{ None }} else {{ {rust_deep} }}");
    }
    let rust_src =
        format!("fn f(c: bool, choice: &mut Choice) {{ choice.effort = {rust_deep}; }}\n");
    let f3 = policy::check_rust("src/deep_if.rs", &rust_src);
    assert!(
        f3.iter().any(|x| x.kind == Kind::HardcodedEffortPin),
        "expected fail-closed Rust effort finding on 18 nested ifs, got: {f3:?}"
    );
}

/// Regression: unresolved leading dynamic Nix path segments (with or without
/// lambda default parameters) must preserve AI/role policy context while
/// non-policy OS namespaces stay clean.
#[test]
fn preserves_policy_context_for_unresolved_leading_nix_path_segments() {
    let with_default = r#"
{ prefix ? "burrow", ... }: {
  ${prefix}.roles.judge.engine = "local-provider";
}
"#;
    let f1 = policy::check_nix("modules/leading_default.nix", with_default);
    assert!(
        f1.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected role engine override via default-bound leading prefix, got: {f1:?}"
    );

    let opaque_leading = r#"
{ ns, k, ... }: {
  ${ns}.roles.judge.engine = "local-provider";
  ${ns}.claude.effort = "budget";
  ${ns}.model = "fast-tier";
  burrow.proj.${k}.judge.engine = "local-provider";
}
"#;
    let f2 = policy::check_nix("modules/leading_opaque.nix", opaque_leading);
    assert_eq!(
        f2.iter()
            .filter(|x| x.kind == Kind::RoleEngineOverride)
            .count(),
        2,
        "expected 2 role engine overrides for dynamic root & roles segments, got: {f2:?}"
    );
    assert!(
        f2.iter().any(|x| x.kind == Kind::HardcodedEffortPin),
        "expected effort pin under dynamic root segment, got: {f2:?}"
    );
    assert!(
        f2.iter().any(|x| x.kind == Kind::HardcodedModelPin),
        "expected model pin under dynamic root segment, got: {f2:?}"
    );

    let default_effort = r#"
{ effort ? "budget", ... }: {
  burrow.claude.effort = effort;
}
"#;
    let f3 = policy::check_nix("modules/default_effort_param.nix", default_effort);
    assert!(
        f3.iter().any(|x| x.kind == Kind::HardcodedEffortPin),
        "expected effort pin via lambda default parameter, got: {f3:?}"
    );

    let clean_os = r#"
{ account, ... }: {
  systemd.user.services."${account}".model = "unrelated";
  hardware.sound.model = "alc295";
}
"#;
    assert_eq!(policy::check_nix("modules/clean_os.nix", clean_os), vec![]);
}

/// Regression: uppercase plugin-defined policy identifiers (`BUDGET`, `FAST`,
/// `LOCAL_PROVIDER`) accepted by `burrow_settings::roles::plain` must not be
/// exempted as placeholders, while exact CLI usage help text stays clean.
#[test]
fn rejects_uppercase_plugin_defined_policy_pins() {
    let rust_src = r#"
fn configure(role: &str, choice: &mut Choice, cmd: &mut Command) {
    let _ = role;
    choice.effort = Some("BUDGET".into());
    choice.model = Some("FAST".into());
    choice.engine = "LOCAL_PROVIDER".into();
    cmd.arg("--effort").arg("BUDGET");
}
"#;
    let rf = policy::check_rust("src/uppercase.rs", rust_src);
    assert_eq!(
        rf.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count(),
        2,
        "expected uppercase effort assignment and CLI pin, got: {rf:?}"
    );
    assert!(
        rf.iter().any(|x| x.kind == Kind::HardcodedModelPin),
        "expected uppercase model pin, got: {rf:?}"
    );
    assert!(
        rf.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected uppercase engine pin, got: {rf:?}"
    );

    let nix_src = r#"
{ ... }: {
  burrow.claude.effort = "BUDGET";
  burrow.engines.antigravity.defaultModel = "FAST";
  burrow.proj.roles.judge.engine = "LOCAL_PROVIDER";
}
"#;
    let nf = policy::check_nix("modules/uppercase.nix", nix_src);
    assert!(
        nf.iter().any(|x| x.kind == Kind::HardcodedEffortPin),
        "expected uppercase Nix effort pin, got: {nf:?}"
    );
    assert!(
        nf.iter().any(|x| x.kind == Kind::HardcodedModelPin),
        "expected uppercase Nix model pin, got: {nf:?}"
    );
    assert!(
        nf.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected uppercase Nix role engine pin, got: {nf:?}"
    );

    // Exact CLI usage help strings remain allowed.
    let usage_src = r#"
fn help() -> &'static str {
    "proj run --effort EFFORT"
}
"#;
    assert_eq!(policy::check_rust("src/help.rs", usage_src), vec![]);
}

/// Regression: custom-role `match`/`if` routing to arbitrary engine-name strings
/// (standalone or via neutrally-named helpers) must be rejected.
#[test]
fn rejects_custom_role_engine_string_routes_and_helpers() {
    let standalone_route = r#"
pub fn route(task: &str) -> &'static str {
    match task {
        "release-manager" => "local-provider",
        _ => "other",
    }
}
"#;
    let f1 = policy::check_rust("src/route.rs", standalone_route);
    assert!(
        f1.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected standalone custom-role route match to fail, got: {f1:?}"
    );

    let standalone_if = r#"
pub fn route_if(task: &str) -> String {
    if task == "release-manager" {
        String::from("local-provider")
    } else {
        String::from("other")
    }
}
"#;
    let f2 = policy::check_rust("src/route_if.rs", standalone_if);
    assert!(
        f2.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected standalone custom-role route if to fail, got: {f2:?}"
    );

    let neutral_helper = r#"
fn pick_label(task: &str) -> &'static str {
    match task {
        "release-manager" => "local-provider",
        _ => "other",
    }
}
fn assign(task: &str, choice: &mut Choice) {
    choice.engine = pick_label(task).into();
}
fn build(task: &str) -> Choice {
    Choice { engine: pick_label(task).into() }
}
"#;
    let f3 = policy::check_rust("src/helper.rs", neutral_helper);
    assert_eq!(
        f3.iter()
            .filter(|x| x.kind == Kind::RoleEngineOverride)
            .count(),
        2,
        "expected both neutral-helper engine assignments to fail, got: {f3:?}"
    );

    let inline_arm_assign = r#"
fn assign(task: &str, choice: &mut Choice) {
    match task {
        "release-manager" => choice.engine = "local-provider".into(),
        _ => {}
    }
}
"#;
    let f4 = policy::check_rust("src/inline.rs", inline_arm_assign);
    assert!(
        f4.iter().any(|x| x.kind == Kind::RoleEngineOverride),
        "expected inline arm engine assignment to fail, got: {f4:?}"
    );

    let parser_ok = r#"
fn parse_label(raw: &str) -> &'static str {
    match raw {
        "local-provider" => "local-provider",
        _ => "other",
    }
}
"#;
    assert_eq!(policy::check_rust("src/parser.rs", parser_ok), vec![]);
}

/// Regression: dash-prefixed labels accepted by `burrow_settings::roles::plain`
/// (such as `"--budget"`, `"--fast"`, and `"-"`) must never be exempted as placeholders.
#[test]
fn rejects_dash_prefixed_plain_policy_labels_in_nix_and_rust() {
    let nix_src = r#"
{ ... }: {
  burrow.claude.effort = "--budget";
  burrow.engines.antigravity.defaultEffort = "-";
  burrow.engines.antigravity.defaultModel = "--fast";
}
"#;
    let nf = policy::check_nix("modules/dash_labels.nix", nix_src);
    assert_eq!(
        nf.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count(),
        2,
        "expected both dash-prefixed Nix effort pins to fail, got: {nf:?}"
    );
    assert!(
        nf.iter().any(|x| x.kind == Kind::HardcodedModelPin),
        "expected dash-prefixed Nix model pin to fail, got: {nf:?}"
    );

    let rust_src = r#"
fn apply(choice: &mut Choice) {
    choice.effort = Some("--budget".into());
    choice.effort = Some("-".into());
    choice.model = Some("--fast".into());
}
"#;
    let rf = policy::check_rust("src/dash_labels.rs", rust_src);
    assert_eq!(
        rf.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count(),
        2,
        "expected both dash-prefixed Rust effort pins to fail, got: {rf:?}"
    );
    assert!(
        rf.iter().any(|x| x.kind == Kind::HardcodedModelPin),
        "expected dash-prefixed Rust model pin to fail, got: {rf:?}"
    );

    // Display formatting fallback `unwrap_or("-")` inside `format!` stays clean.
    let display_ok = r#"
fn summary(model: Option<String>, effort: Option<String>) -> String {
    format!("model={} effort={}", model.as_deref().unwrap_or("-"), effort.as_deref().unwrap_or("-"))
}
"#;
    assert_eq!(policy::check_rust("src/display.rs", display_ok), vec![]);
}

/// Regression: `EFFORT`/`MODEL` metavariable exemption applies only to space-separated
/// flags inside explicit Rust usage/help text, never `--flag=VAL`, command `.arg(...)`,
/// or Nix script strings.
#[test]
fn restricts_cli_metavar_exemption_to_rust_usage_text() {
    let rust_bad = r#"
fn run(cmd: &mut std::process::Command) {
    cmd.arg("--effort=EFFORT");
    cmd.arg("--model=MODEL");
    cmd.arg("--effort").arg("EFFORT");
    cmd.arg("tool --effort EFFORT");
    cmd.arg("tool --model MODEL");
}
"#;
    let rf = policy::check_rust("src/cmd.rs", rust_bad);
    assert_eq!(
        rf.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count(),
        3,
        "expected all three Rust effort command pins to fail, got: {rf:?}"
    );
    assert_eq!(
        rf.iter()
            .filter(|x| x.kind == Kind::HardcodedModelPin)
            .count(),
        2,
        "expected both Rust model command pins to fail, got: {rf:?}"
    );

    let nix_bad = r#"
{ ... }: {
  scriptA = "tool --effort=EFFORT --model=MODEL";
  scriptB = "tool --effort EFFORT --model MODEL";
}
"#;
    let nf = policy::check_nix("modules/metavar.nix", nix_bad);
    assert_eq!(
        nf.iter()
            .filter(|x| x.kind == Kind::HardcodedEffortPin)
            .count(),
        2,
        "expected both Nix effort metavar pins to fail, got: {nf:?}"
    );
    assert_eq!(
        nf.iter()
            .filter(|x| x.kind == Kind::HardcodedModelPin)
            .count(),
        2,
        "expected both Nix model metavar pins to fail, got: {nf:?}"
    );

    let rust_usage_ok = r#"
const USAGE: &str = "Usage: proj run --effort EFFORT --model MODEL";
fn check() -> Result<(), Fail> {
    let _ = Fail::new(2, "proj run --effort EFFORT");
    let _ = Fail::new(2, "proj run --model MODEL");
    Ok(())
}
"#;
    assert_eq!(policy::check_rust("src/usage.rs", rust_usage_ok), vec![]);
}

/// The registry's role names past the original set: each one a branch
/// compares to, outside any role-named binding, pins engine policy as the
/// older names do. Without them in the known-role literals and variants
/// these went through: neither the scrutinee nor the binding says "role".
#[test]
fn rejects_engine_and_model_rules_keyed_on_every_registered_role_name() {
    for (name, variant) in [
        ("advisory", "Advisory"),
        ("machine-inbox", "MachineInbox"),
        ("renovate-sweep", "RenovateSweep"),
        ("watchdog", "Watchdog"),
        ("manual", "Manual"),
    ] {
        let by_literal = format!(
            r#"
pub(crate) fn pick(cfg: &Config, task: &Task) -> Choice {{
    let mut choice = cfg.choice(task);
    if task.kind == "{name}" {{
        choice.engine = cheaper(cfg);
    }}
    choice
}}
"#
        );
        let found = policy::check_rust("crates/burrow-proj/src/pick.rs", &by_literal);
        assert!(
            kinds(&found).contains(&Kind::RoleEngineOverride),
            "{name}: expected RoleEngineOverride, got {found:#?}"
        );

        let by_match = format!(
            r#"
pub(crate) fn tune(cfg: &Config, task: &Task) -> Tuning {{
    match task.kind.as_str() {{
        "{name}" => Tuning {{ model: cfg.small.clone(), ..Tuning::default() }},
        _ => Tuning::default(),
    }}
}}
"#
        );
        let found = policy::check_rust("crates/burrow-proj/src/tune.rs", &by_match);
        assert!(
            kinds(&found).contains(&Kind::RoleModelOrEffortRule),
            "{name}: expected RoleModelOrEffortRule, got {found:#?}"
        );

        let by_variant = format!(
            r#"
pub(crate) fn pick(cfg: &Config, task: &Task) -> Choice {{
    let mut choice = cfg.choice(task);
    if task.kind == Role::{variant} {{
        choice.engine = cheaper(cfg);
    }}
    choice
}}
"#
        );
        let found = policy::check_rust("crates/burrow-proj/src/pick.rs", &by_variant);
        assert!(
            kinds(&found).contains(&Kind::RoleEngineOverride),
            "{variant}: expected RoleEngineOverride, got {found:#?}"
        );
    }
}

/// The role registry says what each role is (its class, its surface, its
/// layer, the flow it answers), never what runs it: its declarations, and
/// code reading them, pass, with the new names among them.
#[test]
fn allows_role_registry_declarations_of_class_and_surface() {
    let registry = r#"
pub const REGISTRY: &[Entry] = &[
    entry("advisory", Class::Upkeep, Surface::Job),
    Entry {
        admission: None,
        ..entry("manual", Class::Manual, Surface::Job)
    },
    entry("machine-inbox", Class::Code, Surface::Job),
    Entry {
        admission: Some(Layer::Review),
        flow: Some(Flow::Judge),
        ..entry("judge", Class::Judge, Surface::JudgeLook)
    },
    entry("renovate-sweep", Class::Upkeep, Surface::Job),
    entry("watchdog", Class::Upkeep, Surface::Job),
];

pub const MANUAL: &str = "manual";

pub fn manual(name: &str) -> bool {
    find(name).is_some_and(|e| e.class == Class::Manual)
}

pub fn kind(role: Option<&str>, inbox: bool) -> Kind {
    match role.filter(|name| !manual(name)) {
        Some(name) if find(name).is_some_and(|e| e.class == Class::Sort) => Kind::Sorting,
        Some(_) => Kind::Automated,
        None if inbox => Kind::Automated,
        None => Kind::Manual,
    }
}

fn class_of(name: &str) -> Class {
    match name {
        "watchdog" | "advisory" | "renovate-sweep" => Class::Upkeep,
        "machine-inbox" => Class::Code,
        "manual" => Class::Manual,
        _ => Class::Code,
    }
}

fn surface_of(role: &str) -> Surface {
    if role == "judge" {
        Surface::JudgeLook
    } else if role == "manual" || role == "watchdog" {
        Surface::Job
    } else {
        Surface::Job
    }
}

pub fn check(name: &str, host: &[String]) -> Result<(), String> {
    if find(name).is_some() || host.iter().any(|r| r == name) {
        return Ok(());
    }
    Err(format!("unknown role {name:?}"))
}
"#;
    assert_eq!(
        policy::check_rust("crates/burrow-settings/src/registry.rs", registry),
        vec![]
    );
}

/// A role a machine's flake declares (an inbox label's role, the inbox's
/// ownerRole, extraRoles, a module's role option) names a role, never an
/// engine: allowed, set literally or computed. Pinning an engine, model or
/// effort beside them is refused as anywhere else.
#[test]
fn allows_host_declared_roles_in_nix_and_still_refuses_pins_beside_them() {
    let declared = r#"
{ config, lib, ... }:
let
  labels = { drift = "career-drift"; };
in {
  burrow.proj.inbox.roles.career-drift = "career-drift";
  burrow.proj.inbox.roles."game-report" = "games";
  burrow.proj.inbox = {
    enable = true;
    roles = { agent-drift = "career-drift"; };
    ownerRole = "inbox";
  };
  burrow.proj.inbox.roles = lib.mapAttrs (_: role: role) labels;
  burrow.proj.inbox.roles = lib.genAttrs [ "drift" ] (_: "career-drift");
  burrow.settings.extraRoles = [ "career-drift" "front-doors" ];
  burrow.autoland.plugins.fix.role = "fix";
  burrow.autoland.reviewer.role = "review";
  options.burrow.proj.inbox.roles = lib.mkOption {
    type = lib.types.attrsOf (lib.types.strMatching "[a-zA-Z0-9-]+");
    default = { };
  };
  options.burrow.settings.extraRoles = lib.mkOption {
    type = lib.types.listOf lib.types.str;
    default = [ "career-drift" ];
  };
}
"#;
    assert_eq!(
        policy::check_nix("modules/machine.nix", declared),
        vec![],
        "host-declared roles are declarations, not pins"
    );

    let pinned = r#"
{ config, lib, ... }: {
  burrow.proj.inbox.roles.career-drift.engine = "local-provider";
  burrow.proj.inbox.roles.career-drift.model = "big";
  burrow.proj.inbox.roles.career-drift.effort = "high";
  burrow.proj.roles.career-drift = "local-provider";
  burrow.proj.roles = lib.genAttrs [ "career-drift" ] (_: "local-provider");
}
"#;
    let found = policy::check_nix("modules/machine.nix", pinned);
    let lines = |kind: Kind| -> Vec<usize> {
        found
            .iter()
            .filter(|f| f.kind == kind)
            .map(|f| f.line)
            .collect()
    };
    assert_eq!(lines(Kind::RoleEngineOverride), [3, 6, 7], "{found:#?}");
    assert_eq!(lines(Kind::HardcodedModelPin), [4], "{found:#?}");
    assert_eq!(lines(Kind::HardcodedEffortPin), [5], "{found:#?}");
}
