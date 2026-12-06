//! The Conary glue, each part beside the program that runs it (src/bin):
//!
//! - landing.rs: burrow-landing, who lands each repository (conaryd or
//!   nobody), its record and conaryd's events file, and the flow's watch
//!   and kicks
//! - ledger_access.rs: burrow-ledger-access, burrow-flow-data and
//!   burrow-flow-pauses, the ledger's and the flow's access, set as root
//! - ledger_door.rs: burrow-ledger-door, undo through the ledger, asked on
//!   a repo's issues
//! - ledger_sync.rs: burrow-ledger-sync, the ledger's pass
//!
//! burrow-flow-files, which reads the files a machine renders for Conary
//! with Conary's own loaders, is a program alone (src/bin/burrow-flow-files).

pub mod landing;
pub mod ledger_access;
pub mod ledger_door;
pub mod ledger_sync;
