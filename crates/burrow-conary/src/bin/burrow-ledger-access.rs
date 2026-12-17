//! burrow-ledger-access DIR USER: see ledger_access.rs.

use std::path::Path;
use std::process::ExitCode;

use burrow_conary::ledger_access::{Access, set, uid_of};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let [_, dir, user] = &args[..] else {
        eprintln!(
            "burrow-ledger-access DIR USER: make the ledger in DIR USER's, and no one else's."
        );
        return ExitCode::from(2);
    };
    let passwd = match std::fs::read_to_string("/etc/passwd") {
        Ok(p) => p,
        Err(e) => {
            eprintln!("/etc/passwd: {e}");
            return ExitCode::FAILURE;
        }
    };
    let access = match uid_of(&passwd, user) {
        Some(owner) => Access { owner },
        None => {
            eprintln!("no user {user}");
            return ExitCode::FAILURE;
        }
    };
    let failed = set(Path::new(dir), &access, &mut |line| eprintln!("{line}"));
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
