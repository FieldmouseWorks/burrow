//! burrow-flow-pauses SRC DST USER CONTROLLER: mirror only the flow's pause
//! files from SRC (owned by CONTROLLER) into DST, readable by USER alone.

use std::path::Path;
use std::process::ExitCode;

use burrow_conary::ledger_access::flow::Owner;
use burrow_conary::ledger_access::pauses::mirror;
use burrow_conary::ledger_access::{ids_of, uid_of};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let [_, src, dst, user, controller] = &args[..] else {
        eprintln!(
            "burrow-flow-pauses SRC DST USER CONTROLLER: mirror only flow pause files\n\
             from CONTROLLER's SRC into USER's DST."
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
    let Some((uid, gid)) = ids_of(&passwd, user) else {
        eprintln!("no user {user}");
        return ExitCode::FAILURE;
    };
    let Some(controller_uid) = uid_of(&passwd, controller) else {
        eprintln!("no user {controller}");
        return ExitCode::FAILURE;
    };
    match mirror(
        Path::new(src),
        Path::new(dst),
        Owner { uid, gid },
        controller_uid,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
