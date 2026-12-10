use super::*;

fn words(w: &[&str]) -> Vec<OsString> {
    w.iter().map(OsString::from).collect()
}

/// The guest's environment, as `heavy` reads it.
fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
    move |name| {
        vars.iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| OsString::from(v))
    }
}

const SOCKET: &str = "/run/agent/heavy.sock";

#[test]
fn inside_a_slot_heavy_runs_the_command_without_asking_the_host() {
    let args = words(&["--", "heavy", "--", "make", "-j"]);
    let command = &args[1..];
    // The outer heavy's command is in the host's slot: a second connection
    // would wait on the first while it waits on this one.
    for slot in ["host", "1", "all"] {
        for vars in [
            &[("HEAVY_SLOT", slot), ("HEAVY_SOCKET", SOCKET)][..],
            &[("HEAVY_SLOT", slot)],
        ] {
            assert_eq!(
                plan(&args, env(vars)),
                Ok(Heavy::Inside {
                    program: &command[0],
                    args: &command[1..],
                }),
                "{vars:?}"
            );
        }
    }
}

#[test]
fn outside_a_slot_heavy_asks_the_host_for_one() {
    let args = words(&["make", "-j"]);
    // Unset or empty, as burrow-heavy reads it.
    for vars in [
        &[("HEAVY_SOCKET", SOCKET)][..],
        &[("HEAVY_SLOT", ""), ("HEAVY_SOCKET", SOCKET)],
    ] {
        assert_eq!(
            plan(&args, env(vars)),
            Ok(Heavy::Slot {
                socket: SOCKET.into(),
                program: &args[0],
                args: &args[1..],
                timeout: None,
            }),
            "{vars:?}"
        );
    }
    assert_eq!(
        plan(&args, env(&[])),
        Err("heavy isn't granted to this plugin".to_owned())
    );
}

#[test]
fn a_call_without_a_command_is_refused_in_a_slot_or_not() {
    for args in [&[][..], &["--"]] {
        for vars in [&[("HEAVY_SOCKET", SOCKET)][..], &[("HEAVY_SLOT", "host")]] {
            assert_eq!(
                plan(&words(args), env(vars)),
                Err("usage: heavy -- COMMAND...".to_owned()),
                "{args:?} {vars:?}"
            );
        }
    }
}

#[test]
fn heavys_options_are_read_as_the_hosts_heavy_reads_them() {
    // A caller's words work in a plugin's VM as on the host: the gate's
    // `--timeout 0 --`, a class, a wait, `--nix-jobs`.
    let vars = &[("HEAVY_SOCKET", SOCKET)][..];
    for (said, timeout) in [
        (&["--timeout", "0", "--", "nix", "build"][..], None),
        (
            &[
                "--first",
                "--wait",
                "5",
                "--nix-jobs",
                "2",
                "--",
                "nix",
                "build",
            ],
            None,
        ),
        (&["--timeout", "7200", "--gate", "nix", "build"], Some(7200)),
    ] {
        let args = words(said);
        let command = &args[args.len() - 2..];
        assert_eq!(
            plan(&args, env(vars)),
            Ok(Heavy::Slot {
                socket: SOCKET.into(),
                program: &command[0],
                args: &command[1..],
                timeout,
            }),
            "{said:?}"
        );
        // In a slot already, the command itself, as burrow-heavy runs it.
        assert_eq!(
            plan(&args, env(&[("HEAVY_SLOT", "host")])),
            Ok(Heavy::Inside {
                program: &command[0],
                args: &command[1..],
            }),
            "{said:?}"
        );
    }
    // Words heavy can't read are refused, as heavy refuses them.
    for said in [
        &["--timeout", "--", "make"][..],
        &["--timeout"],
        &["--wait", "x", "make"],
    ] {
        assert_eq!(
            plan(&words(said), env(vars)),
            Err("usage: heavy -- COMMAND...".to_owned()),
            "{said:?}"
        );
    }
}

#[test]
fn heavy_timeout_env_sets_default_and_parses_slot_grant() {
    let args = words(&["--", "nix", "build"]);
    let command = &args[1..];
    for (vars, expected) in [
        (
            &[("HEAVY_SOCKET", SOCKET), ("HEAVY_TIMEOUT", "0")][..],
            None,
        ),
        (
            &[("HEAVY_SOCKET", SOCKET), ("HEAVY_TIMEOUT", "7200")],
            Some(7200),
        ),
        (&[("HEAVY_SOCKET", SOCKET), ("HEAVY_TIMEOUT", "bad")], None),
    ] {
        assert_eq!(
            plan(&args, env(vars)),
            Ok(Heavy::Slot {
                socket: SOCKET.into(),
                program: &command[0],
                args: &command[1..],
                timeout: expected,
            }),
            "{vars:?}"
        );
    }
    let flagged = words(&["--timeout", "30", "--", "nix", "build"]);
    assert_eq!(
        plan(
            &flagged,
            env(&[("HEAVY_SOCKET", SOCKET), ("HEAVY_TIMEOUT", "0")])
        ),
        Ok(Heavy::Slot {
            socket: SOCKET.into(),
            program: &flagged[3],
            args: &flagged[4..],
            timeout: Some(30),
        })
    );

    assert_eq!(
        parse_slot_grant("3\n"),
        Some(("3", burrow_heavy::DEFAULT_GRACE))
    );
    assert_eq!(parse_slot_grant("3 2\n"), Some(("3", 2)));
    assert_eq!(
        parse_slot_grant("3 bad\n"),
        Some(("3", burrow_heavy::DEFAULT_GRACE))
    );
    assert_eq!(parse_slot_grant(""), None);
    assert_eq!(parse_slot_grant("   \n"), None);
}
