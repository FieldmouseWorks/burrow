//! burrow-house: the house rules a machine can read, held to every PR
//! (house/rules.md). burrow's house action runs it on each PR of a repo that
//! calls it (.github/actions/house), on every push and whenever the PR's
//! title or body is edited, and each rule is a commit status of its own,
//! `house/RULE (#N)`:
//!
//!   - title: the PR's title is `area: plain sentence`, the house commit
//!     style. The steward squash-merges, so the title is the subject main
//!     gets.
//!   - rust-first: a PR that adds Python, or grows Python and shell by more
//!     than a fix does, says why it isn't Rust on a line starting
//!     `Why not Rust:` unless the path has a standing waiver in
//!     `rust-first-allow`. A new shell script counts its lines, so glue passes.
//!   - timers: work starts from events, so a PR that adds a timer (a systemd
//!     timer, `startAt`, a cron schedule) says why on a `Why a timer:` line.
//!   - file-size: a non-test code file's line limit is a backstop, not the
//!     measure (test files and Rust inline `#[cfg(test)]` blocks don't count).
//!     A PR that pushes a file across the limit (over it at the head, at or
//!     under it or absent before) splits it, adds a standing waiver in
//!     `file-size-allow`, or says why not on a `Why not split:` line. Growing
//!     a file already over the limit fails without a standing waiver in
//!     `file-size-allow`, and a body line does not pass it.
//!   - model-names: tracked files never name a model, so a PR that adds a
//!     line naming one says why on a `Why a model name:` line. A repo whose
//!     subject is models (wend records which one wrote each fix) turns it
//!     off.
//!   - branch: the PR's head isn't under Renovate's branch prefix,
//!     `renovate/`, unless Renovate opened the PR (its body ends with
//!     Renovate's mark: the PR's author can't say, as Renovate and jobs act
//!     on GitHub as the same App). Renovate takes every branch there as its
//!     own, and retitles the PR of one it has no update for `... -
//!     abandoned`, the subject main would get. No line passes it: the work
//!     moves to a branch of its own. A fork's branch isn't Renovate's.
//!   - mention: the title and body never write the mention that calls
//!     Codex's GitHub connector, even in backticks. The connector reads a
//!     PR that writes it as a task, answers that the repo needs an
//!     environment, and posts no review of the head, which then waits for
//!     the steward's late ask as the owner (burrow#1293). No line passes
//!     it: the words change.
//!
//! Each rule's line goes in the PR's body, starting a line of its own, with a
//! reason after it (rules.rs says what counts as one). The check reads the
//! title and body when it runs, so fixing either runs it again and the new
//! status replaces the old: a commit keeps one status per context, the
//! newest, and the PR's number in it keeps another PR at the same commit
//! from replacing it. check.rs says how runs that overlap leave the last
//! word with the PR as it is.
//!
//! Two more read the repo, not a PR, and post no status:
//!
//!   - canon.rs: I8 (docs/CANON.md), every crate in `crates/` named in the
//!     canon's crate map, which the repo's own test holds it to.
//!   - a timer a PR adds in a Nix file with no `timerReason` beside it gets
//!     a `::warning` in the run's log (I4). It changes no verdict: the
//!     option and its check come with the pipeline switch.

pub mod authors;
pub mod canon;
pub mod check;
pub mod diff;
pub mod github;
pub mod policy;
pub mod rules;
mod rust_cfg_test;
pub mod sync;

pub use rules::{status_context, status_pr};
