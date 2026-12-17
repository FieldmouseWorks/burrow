//! The Conary glue, each part beside the program that runs it (src/bin):
//!
//! - ledger_access.rs: burrow-ledger-access, the ledger's access, set as root
//! - ledger_sync.rs: burrow-ledger-sync, the ledger's pass

pub mod ledger_access;
pub mod ledger_sync;
