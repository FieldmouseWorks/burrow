//! flaky: the GitHub side of quarantining flaky tests. The rules, and what a
//! gate does, are burrow's docs/CANON.md, "Flaky tests".

pub mod actions;
pub mod filing;
pub mod quarantine;
pub mod report;
pub mod run;
pub mod test;
