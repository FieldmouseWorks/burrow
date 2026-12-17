//! Every `nix eval` the runner starts, made one way ([`nix_eval`]): with
//! the evaluator's collector told to collect more often and hold less.
//!
//! Nix evaluates on Boehm GC, which grows its heap rather than collect
//! until what it allocates since the last collection reaches what it holds
//! divided by its free-space divisor (`GC_FREE_SPACE_DIVISOR`, 3 unless
//! set). An evaluation of NixOS tests holds tens of gigabytes, so at 3 it
//! runs far past what it keeps alive before it collects. Nix itself sets
//! only the initial heap (`GC_INITIAL_HEAP_SIZE`, `src/libexpr/eval-gc.cc`)
//! and leaves the divisor to the environment. At [`FREE_SPACE_DIVISOR`]
//! it collects about twice as often and its peak stays nearer what it
//! keeps alive, for some time collecting; a caller's own
//! `GC_FREE_SPACE_DIVISOR`, set even empty, is left as it is.
use super::*;
use std::ffi::OsStr;

/// Boehm GC's free-space divisor for every evaluation the runner starts.
pub(crate) const FREE_SPACE_DIVISOR: &str = "6";

/// `nix eval` with `args`, its collector tuned unless the caller tuned it.
pub(crate) fn nix_eval(args: &[&str]) -> Command {
    let mut c = cmd("nix", &["eval"]);
    c.args(args);
    tuned(&mut c, env::var_os("GC_FREE_SPACE_DIVISOR").as_deref());
    c
}

/// Gives `c` [`FREE_SPACE_DIVISOR`] unless `caller` (the caller's own
/// `GC_FREE_SPACE_DIVISOR`, which `c` inherits) says otherwise.
fn tuned(c: &mut Command, caller: Option<&OsStr>) {
    if caller.is_none() {
        c.env("GC_FREE_SPACE_DIVISOR", FREE_SPACE_DIVISOR);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn divisor(c: &Command) -> Option<String> {
        c.get_envs()
            .find(|(k, _)| *k == "GC_FREE_SPACE_DIVISOR")
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    }

    /// With nothing set by the caller, every evaluation collects more often.
    #[test]
    fn an_evaluation_collects_more_often() {
        let mut c = cmd("nix", &["eval"]);
        tuned(&mut c, None);
        assert_eq!(divisor(&c).as_deref(), Some(FREE_SPACE_DIVISOR));
        assert_eq!(FREE_SPACE_DIVISOR, "6");
    }

    /// A caller's own divisor, even empty (Boehm's default), is inherited
    /// as it is, not replaced.
    #[test]
    fn a_callers_own_divisor_stands() {
        for caller in ["2", "12", ""] {
            let mut c = cmd("nix", &["eval"]);
            tuned(&mut c, Some(OsStr::new(caller)));
            assert_eq!(divisor(&c), None, "{caller:?}");
        }
    }

    /// `nix_eval` is `nix eval` with its arguments, in order.
    #[test]
    fn nix_eval_is_nix_eval_with_its_arguments() {
        let c = nix_eval(&["--json", "flake#.", "--apply", "o: 1"]);
        assert_eq!(c.get_program(), "nix");
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy()).collect();
        assert_eq!(args, ["eval", "--json", "flake#.", "--apply", "o: 1"]);
    }
}
