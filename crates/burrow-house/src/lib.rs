//! burrow-house: the mechanical house rules held to every PR
//! (house/rules.md). burrow's house action runs it on each PR of a repo that
//! calls it (.github/actions/house), on every push and whenever the PR's
//! title or body is edited, and each rule is a commit status of its own,
//! `house/RULE (#N)`:
//!
//!   - title: the PR's title is `area: plain sentence`, the house commit
//!     style. PRs squash-merge onto main, so the title becomes main's commit
//!     subject.
//!   - file-size: a non-test code file's line limit is a backstop, not the
//!     measure (test files and Rust inline `#[cfg(test)]` blocks don't count).
//!     A PR that pushes a file across the limit or grows a file already over
//!     the limit fails unless the path has a standing waiver in
//!     `file-size-allow`.
//!   - branch: the PR's head isn't under Renovate's branch prefix,
//!     `renovate/`, unless Renovate opened the PR (its body ends with
//!     Renovate's mark). Renovate takes every branch there as its own, and
//!     retitles the PR of one it has no update for `... - abandoned`, the
//!     subject main would get. A fork's branch isn't Renovate's.
//!   - mention: the title and body never write the mention that calls
//!     Codex's GitHub connector, even in backticks.
//!
//! The canon test reads the repo, not a PR, and posts no status:
//!
//!   - canon.rs: I8 (docs/CANON.md), every crate in `crates/` named in the
//!     canon's crate map.

pub mod canon;
pub mod check;
pub mod diff;
pub mod github;
pub mod rules;
mod rust_cfg_test;

pub use rules::{status_context, status_pr};
