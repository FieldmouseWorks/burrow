//! What every Conary flow plugin and its producer share (Conary's
//! `docs/m6-plugins.md`, B2): the flow runs a thin plugin, which forwards
//! each work request over a Unix socket to its producer, a long-lived
//! service with its own system user and its own key.
//!
//! - [`plugin`]: the plugin's side. It answers `describe` and Conary's
//!   conformance fixtures itself, forwards everything else, and fails on
//!   any producer error.
//! - [`serve`]: the producer's socket. Only the flow's controller user may
//!   ask (`SO_PEERCRED`), and a request's work lives only as long as its
//!   connection: a closed one stops it and publishes nothing.
//! - [`records`]: what a producer keeps durably, before it publishes, to
//!   finish publication after a crash. Never read back but at startup, so
//!   never an answer to a later request.
//! - [`sign`]: the producer's key, from its systemd credential only, and
//!   the results it signs, each from its record as it's published. Nothing
//!   signs a statement a caller hands it.
//! - [`brief`]: the review, fix and judge briefs' policy text, in one place.
//! - [`credential`]: a producer's secrets, from its systemd credentials
//!   only.
//! - [`jobs`]: work a producer runs as a proj job, on a role from the role
//!   map, stopped with its request.
//! - [`units`]: work run as a unit of its own, as a user systemd makes for
//!   it, which only the producer starts and stops, and how it ended.
//! - [`egress`]: a look's filtered HTTPS CONNECT egress gate and bridge.
//! - [`mirror`]: a producer's bare mirror of a repo, the one place one is
//!   made or fetched into: locked per repo across processes, made whole or
//!   not at all, fetched within bounds, its refs held by leases and the
//!   rest expired.
//! - [`publish`]: a record's check run, completed once: with its signed
//!   result, or as `cancelled` when its work is abandoned before it's
//!   committed; and startup reconciliation, which does the same for what a
//!   crash left.

pub mod brief;
pub mod credential;
pub mod egress;
pub mod jobs;
pub mod mirror;
pub mod plugin;
pub mod publish;
pub mod records;
pub mod serve;
pub mod sign;
pub mod units;
mod wire;

#[cfg(test)]
mod resolve_parity_tests;
#[cfg(test)]
mod tests;
