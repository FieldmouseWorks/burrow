//! Trusted machine-wide Nix evaluation memory reservation coordinator daemon.

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use burrow_process::eval_reserve::{DEFAULT_SOCKET, serve};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let socket = args
        .next()
        .map_or_else(|| PathBuf::from(DEFAULT_SOCKET), PathBuf::from);
    let state_dir = args
        .next()
        .map_or_else(|| PathBuf::from("/var/lib/burrow-eval"), PathBuf::from);
    if args.next().is_some() {
        let _ = writeln!(
            io::stderr().lock(),
            "usage: burrow-eval-reserve [SOCKET_PATH [STATE_DIR]]"
        );
        return ExitCode::from(2);
    }
    if let Err(e) = serve(&socket, &state_dir) {
        let _ = writeln!(io::stderr().lock(), "burrow-eval-reserve: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
