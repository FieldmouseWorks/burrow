//! Dependency upkeep, every program of it in layer `jobs`:
//!
//! - renovate.rs: renovate-run and renovate-sweep, Renovate over every repo
//!   it covers and the Renovate PRs that can't merge themselves
//! - cargo_follow.rs: cargo-follow, a Cargo pin on another repo's default
//!   branch moved to its head when that changes what the pin's crates build
//! - advisory_watch.rs: advisory-watch, new vulnerabilities in what the
//!   machine and its projects run
//! - lock_age.rs: lock-age, a lock file refresh held to the longest release
//!   age its Renovate config sets

pub mod advisory_watch;
pub mod cargo_follow;
pub mod lock_age;
pub mod renovate;
