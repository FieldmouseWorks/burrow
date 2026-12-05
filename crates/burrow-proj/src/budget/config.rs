//! Configurable per-session context, per-turn cost, and lifetime job cost
//! ceilings, plus host-configured pricing assumptions for unpriced telemetry.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Default maximum single-request session context occupancy (tokens).
pub const DEFAULT_SESSION_CONTEXT_TOKENS: u64 = 200_000;
/// Default maximum USD cost per turn.
pub const DEFAULT_TURN_COST_USD: f64 = 3.0;
/// Default maximum lifetime USD cost per job across turns, retries and engines.
pub const DEFAULT_JOB_COST_USD: f64 = 25.0;

fn default_session_context_tokens() -> u64 {
    DEFAULT_SESSION_CONTEXT_TOKENS
}

fn default_turn_cost_usd() -> f64 {
    DEFAULT_TURN_COST_USD
}

fn default_job_cost_usd() -> f64 {
    DEFAULT_JOB_COST_USD
}

/// Explicit policy when an engine emits usage without measured USD cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnavailableTelemetry {
    /// Apply host-configured `pricing` assumptions to estimate cost (explicitly
    /// labelled as an estimate, never measured money); if no pricing matches,
    /// record telemetry as unavailable while continuing to enforce token caps.
    #[default]
    Estimate,
    /// Fail closed: stop the job if a run reports usage without measured cost
    /// (and, when pricing is configured, without a matching estimate).
    Stop,
    /// Enforce context-token ceilings and flag unavailable cost telemetry in
    /// reports without applying estimates or stopping on missing USD.
    TokenOnly,
}

impl UnavailableTelemetry {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Estimate => "estimate",
            Self::Stop => "stop",
            Self::TokenOnly => "token-only",
        }
    }
}

/// Host-configured USD pricing per 1,000,000 tokens for estimating cost when an
/// engine omits measured `total_cost_usd`. Generic code carries no model names
/// or built-in prices; any rate here comes solely from host configuration and
/// is printed in reports whenever applied.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenPricing {
    #[serde(default)]
    pub input_per_million: f64,
    #[serde(default)]
    pub output_per_million: f64,
    #[serde(default)]
    pub cache_read_per_million: f64,
    #[serde(default)]
    pub cache_write_per_million: f64,
}

impl TokenPricing {
    pub fn validate(&self, key: &str) -> Result<(), String> {
        for (field, value) in [
            ("inputPerMillion", self.input_per_million),
            ("outputPerMillion", self.output_per_million),
            ("cacheReadPerMillion", self.cache_read_per_million),
            ("cacheWritePerMillion", self.cache_write_per_million),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(format!(
                    "budgets.pricing.{key}.{field} must be a non-negative finite number"
                ));
            }
        }
        Ok(())
    }

    /// Estimate USD cost for `[input, output, cache_read, cache_write]` tokens.
    pub fn estimate_usd(&self, tokens: [u64; 4]) -> f64 {
        const SCALE: f64 = 1_000_000.0;
        (tokens[0] as f64 / SCALE) * self.input_per_million
            + (tokens[1] as f64 / SCALE) * self.output_per_million
            + (tokens[2] as f64 / SCALE) * self.cache_read_per_million
            + (tokens[3] as f64 / SCALE) * self.cache_write_per_million
    }

    pub fn display_rates(&self) -> String {
        format!(
            "in=${:.4}/1M out=${:.4}/1M cache-read=${:.4}/1M cache-write=${:.4}/1M",
            self.input_per_million,
            self.output_per_million,
            self.cache_read_per_million,
            self.cache_write_per_million
        )
    }
}

/// Configurable per-session context, per-turn cost, and lifetime job cost
/// ceilings enforced for every job (human-opened included).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Budgets {
    #[serde(default = "default_session_context_tokens")]
    pub session_context_tokens: u64,
    #[serde(default = "default_turn_cost_usd")]
    pub turn_cost_usd: f64,
    #[serde(default = "default_job_cost_usd")]
    pub job_cost_usd: f64,
    #[serde(default)]
    pub unavailable_telemetry: UnavailableTelemetry,
    /// Optional host-configured pricing assumptions keyed by model id, engine
    /// name, or `"default"`.
    #[serde(default)]
    pub pricing: BTreeMap<String, TokenPricing>,
    /// Optional `OWNER/NAME` repository where planning-bug reports are filed
    /// for jobs without an existing source issue.
    #[serde(default)]
    pub report_repo: Option<String>,
}

impl Default for Budgets {
    fn default() -> Self {
        Self {
            session_context_tokens: DEFAULT_SESSION_CONTEXT_TOKENS,
            turn_cost_usd: DEFAULT_TURN_COST_USD,
            job_cost_usd: DEFAULT_JOB_COST_USD,
            unavailable_telemetry: UnavailableTelemetry::Estimate,
            pricing: BTreeMap::new(),
            report_repo: None,
        }
    }
}

impl Budgets {
    pub fn validate(&self) -> Result<(), String> {
        if self.session_context_tokens == 0 {
            return Err("budgets.sessionContextTokens must be positive".into());
        }
        if !self.turn_cost_usd.is_finite() || self.turn_cost_usd <= 0.0 {
            return Err("budgets.turnCostUsd must be positive and finite".into());
        }
        if !self.job_cost_usd.is_finite() || self.job_cost_usd <= 0.0 {
            return Err("budgets.jobCostUsd must be positive and finite".into());
        }
        for (key, rate) in &self.pricing {
            if key.trim().is_empty() {
                return Err("budgets.pricing keys cannot be empty".into());
            }
            rate.validate(key)?;
        }
        if let Some(repo) = &self.report_repo
            && !valid_repo(repo)
        {
            return Err(format!(
                "budgets.reportRepo must be OWNER/NAME, got {repo:?}"
            ));
        }
        Ok(())
    }

    /// Look up the host-configured pricing assumption for `(engine, model)`.
    /// Checks exact model id first, then engine name, then `"default"`.
    pub fn pricing_for(
        &self,
        engine: &str,
        model: Option<&str>,
    ) -> Option<(String, &TokenPricing)> {
        if let Some(m) = model.filter(|m| !m.trim().is_empty())
            && let Some(rate) = self.pricing.get(m)
        {
            return Some((m.to_owned(), rate));
        }
        if !engine.trim().is_empty()
            && let Some(rate) = self.pricing.get(engine)
        {
            return Some((engine.to_owned(), rate));
        }
        self.pricing
            .get("default")
            .map(|rate| ("default".to_owned(), rate))
    }

    /// Remaining native USD budget in micro-dollars for an invocation, given
    /// current turn spend and lifetime job spend. Returns `None` if already at
    /// or past a cost ceiling.
    pub fn remaining_micros(&self, turn_spent_usd: f64, job_spent_usd: f64) -> Option<i64> {
        let turn_left = self.turn_cost_usd - turn_spent_usd;
        let job_left = self.job_cost_usd - job_spent_usd;
        let left = turn_left.min(job_left);
        if !left.is_finite() || left <= 0.0 {
            return None;
        }
        let micros = (left * 1_000_000.0).floor() as i64;
        Some(micros.max(1))
    }
}

fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    let ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    ok(owner) && ok(name)
}
