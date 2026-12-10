//! Trusted machine-wide Nix evaluation memory reservation coordinator daemon,
//! and `status`, which asks a running one what it holds.
//!
//! `burrow-eval-reserve [SOCKET_PATH [STATE_DIR]]` serves (as its unit
//! starts it); `burrow-eval-reserve status [--json] [SOCKET_PATH]` prints
//! the live leases, the machine's memory and the learned peaks. Root and
//! the coordinator's own user see every lease and peak by name; anyone
//! else sees their own leases by name and the rest by owner and size.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use burrow_process::eval_reserve::{DEFAULT_SOCKET, render_status, serve, socket_status};

const USAGE: &str = "usage: burrow-eval-reserve [SOCKET_PATH [STATE_DIR]]\n       burrow-eval-reserve status [--json] [SOCKET_PATH]";
const STATE_DIR: &str = "/var/lib/burrow-eval";

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Serve { socket: PathBuf, state_dir: PathBuf },
    Status { socket: PathBuf, json: bool },
}

fn parse(args: &[OsString]) -> Result<Mode, String> {
    if args.first().is_some_and(|a| a == "status") {
        let mut json = false;
        let mut socket = None;
        for arg in &args[1..] {
            if arg == "--json" && !json {
                json = true;
            } else if arg.to_string_lossy().starts_with('-') || socket.is_some() {
                return Err(format!("unexpected argument {}", arg.to_string_lossy()));
            } else {
                socket = Some(PathBuf::from(arg));
            }
        }
        return Ok(Mode::Status {
            socket: socket.unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET)),
            json,
        });
    }
    if args.len() > 2 {
        return Err("too many arguments".to_owned());
    }
    Ok(Mode::Serve {
        socket: args
            .first()
            .map_or_else(|| PathBuf::from(DEFAULT_SOCKET), PathBuf::from),
        state_dir: args
            .get(1)
            .map_or_else(|| PathBuf::from(STATE_DIR), PathBuf::from),
    })
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mode = match parse(&args) {
        Ok(mode) => mode,
        Err(why) => {
            let _ = writeln!(io::stderr().lock(), "burrow-eval-reserve: {why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match mode {
        Mode::Serve { socket, state_dir } => {
            if let Err(e) = serve(&socket, &state_dir) {
                let _ = writeln!(io::stderr().lock(), "burrow-eval-reserve: {e}");
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        Mode::Status { socket, json } => {
            let status = match socket_status(&socket) {
                Ok(status) => status,
                Err(e) => {
                    let _ = writeln!(io::stderr().lock(), "burrow-eval-reserve status: {e}");
                    return ExitCode::from(1);
                }
            };
            let shown = if json {
                match serde_json::to_string_pretty(&status) {
                    Ok(text) => text + "\n",
                    Err(e) => {
                        let _ = writeln!(io::stderr().lock(), "burrow-eval-reserve status: {e}");
                        return ExitCode::from(1);
                    }
                }
            } else {
                render_status(&status, burrow_process::stamp().as_millis() as u64)
            };
            if io::stdout().lock().write_all(shown.as_bytes()).is_err() {
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn serving_takes_the_same_words_its_unit_gives_it() {
        assert_eq!(
            parse(&args(&[])),
            Ok(Mode::Serve {
                socket: DEFAULT_SOCKET.into(),
                state_dir: STATE_DIR.into()
            })
        );
        assert_eq!(
            parse(&args(&[
                "/run/burrow-eval/reserve.sock",
                "/var/lib/burrow-eval"
            ])),
            Ok(Mode::Serve {
                socket: "/run/burrow-eval/reserve.sock".into(),
                state_dir: "/var/lib/burrow-eval".into()
            })
        );
        assert_eq!(
            parse(&args(&["/tmp/x.sock"])),
            Ok(Mode::Serve {
                socket: "/tmp/x.sock".into(),
                state_dir: STATE_DIR.into()
            })
        );
        assert!(parse(&args(&["a", "b", "c"])).is_err());
    }

    #[test]
    fn status_takes_json_and_a_socket_in_either_order() {
        assert_eq!(
            parse(&args(&["status"])),
            Ok(Mode::Status {
                socket: DEFAULT_SOCKET.into(),
                json: false
            })
        );
        for words in [
            &["status", "--json", "/tmp/x.sock"][..],
            &["status", "/tmp/x.sock", "--json"],
        ] {
            assert_eq!(
                parse(&args(words)),
                Ok(Mode::Status {
                    socket: "/tmp/x.sock".into(),
                    json: true
                })
            );
        }
        for words in [
            &["status", "--verbose"][..],
            &["status", "a.sock", "b.sock"],
            &["status", "--json", "--json"],
        ] {
            assert!(parse(&args(words)).is_err(), "{words:?}");
        }
    }
}
