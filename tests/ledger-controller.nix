# The flow's controller (burrow.ledger.controllerUser, Conary's
# docs/m6-plugins.md, B3): a user of its own that the flow, its workers and
# so its plugins run as, and the only user that may open a producer's
# socket. Producers listen each in a directory of their own under one only
# the controller's group may enter, so burrow.user, whom every authoring
# session runs as, can't reach one at all; each producer checks its peer
# too (crates/burrow-producer). The controller signs the ledger as
# burrow.user's writers do (a flow with a train or evidence signs its ops),
# through ACLs naming it: on a ledger set up after it, and on one that was
# burrow.user's alone before. Nobody else gets the key, a producer in the
# controller's group included, a link the controller puts in the ledger
# leads that access nowhere else, and a controller changed or turned off
# keeps nothing. With the option off nothing changes.
#
# cn here is a stand-in that touches the ledger's files as Conary's writer
# does (conary-core's log.rs, conary-flow's cache/ and train/held.rs):
# it proves the permissions, not a real conaryd's train.
#
#   nix build .#checks.x86_64-linux.ledger-controller -L
{ self, pkgs, accessTests }:
let
  cn = pkgs.writeShellApplication {
    name = "cn";
    runtimeInputs = [ pkgs.coreutils pkgs.util-linux ];
    text = ''
      d=''${CONARY_LEDGER:-}
      # One op, signed: under the lock, with the key read, appended to the
      # log and the merge bases in place, and the anchor renamed in.
      sign() {
        exec 9>>"$d/lock"
        flock 9
        [ "$(head -c 32 "$d/key" | wc -c)" = 32 ]
        echo "$(id -un) $1" >>"$d/ops.jsonl"
        echo "$1 base" >>"$d/merge-bases"
        echo "$(wc -l <"$d/ops.jsonl") $(id -un)" >"$d/.anchor.$$.new"
        mv -f "$d/.anchor.$$.new" "$d/anchor"
      }
      # One train op, as Conary's train/held.rs locks it: the repo's train lock
      # under train/ first, then the ledger's writer lock.
      train() {
        mkdir -p "$d/train"
        exec 8>>"$d/train/$1.lock"
        flock 8
        sign "$2"
      }
      case $1 in
        # As Conary sets a ledger up: its key made readable by its owner
        # only and linked into place, the rest renamed in, and the etags
        # cache the writer's alone.
        init)
          (umask 077; head -c 32 /dev/urandom >"$d/.key.new")
          ln "$d/.key.new" "$d/key"
          rm "$d/.key.new"
          echo public >"$d/.key.pub.new"
          mv "$d/.key.pub.new" "$d/key.pub"
          : >>"$d/lock"
          : >>"$d/ops.jsonl"
          mkdir -m 0700 "$d/etags"
          # An answer, 0600 as Conary's tempfile makes it: a default ACL
          # would override a umask.
          echo etag >"$d/etags/h1"
          chmod 600 "$d/etags/h1"
          echo "0 $(id -un)" >"$d/anchor"
          ;;
        # A sync of one repo says it's done, as `cn sync --help` has it.
        sync)
          sign "$2"
          echo "{\"repo\":\"$2\",\"outcome\":\"done\",\"prs\":[],\"refused\":[]}"
          ;;
        sign) sign "$2" ;;
        train) train "$2" "$3" ;;
      esac
    '';
  };
  gh = pkgs.writeShellScriptBin "gh" ''
    case "$*" in
      "auth token") echo gho_stand_in ;;
      *) exit 1 ;;
    esac
  '';
  ledger = {
    enable = true;
    package = cn;
    inherit gh;
    owners = [ "sam" ];
    anchorRepo = "sam/homelab";
    reviewers = [ { login = "steward[bot]"; id = 2; } ];
  };
  python = "${pkgs.python3}/bin/python3";
  # A producer's socket as the kit binds it: open to anyone (0666), its
  # peer check the producer's own gate.
  listen = pkgs.writeText "listen.py" ''
    import os, socket
    path = os.path.join(os.environ["RUNTIME_DIRECTORY"], "p.sock")
    s = socket.socket(socket.AF_UNIX)
    s.bind(path)
    os.chmod(path, 0o666)
    s.listen()
    while True:
        c, _ = s.accept()
        c.sendall(b"ok\n")
        c.close()
  '';
  ask = pkgs.writeText "ask.py" ''
    import socket, sys
    s = socket.socket(socket.AF_UNIX)
    s.connect("/run/conary-producers/test/p.sock")
    sys.stdout.write(s.makefile().readline())
  '';
  node = controller: { config, lib, ... }: {
    imports = [ (import ./pipeline-on.nix { }) self.nixosModules.ledger ];
    burrow.ledger = ledger // lib.optionalAttrs controller { controllerUser = "conary-flow"; };
    burrow.events.enable = lib.mkForce false;
    users.users.dev.isNormalUser = true;
    # Someone else in burrow.user's group, who never gets the key.
    users.users.other = { isNormalUser = true; group = config.users.users.dev.group; };
    environment.systemPackages = [ pkgs.acl ];
    # A producer, as a user of its own, wired as a producer's unit is.
    systemd.services.producer = lib.mkIf (config.burrow.ledger.controllerUser != null) {
      serviceConfig = config.burrow.ledger.flow.producer "test" // {
        User = "nobody";
        ExecStart = "${python} ${listen}";
      };
    };
    # The controller changed, and turned off.
    specialisation = lib.mkIf controller {
      moved.configuration.burrow.ledger.controllerUser = lib.mkForce "conary-flow2";
      retired.configuration.burrow.ledger.controllerUser = lib.mkForce null;
    };
    # The flow signing an op (a train's join, leave or step, evidence), as
    # the flow's units run: as its user, on its state.
    systemd.services."flow@" = {
      environment = config.burrow.ledger.env // config.burrow.ledger.flow.env;
      serviceConfig = {
        Type = "oneshot";
        User = config.burrow.ledger.flow.user;
        ExecStart = "${cn}/bin/cn sign %i";
      };
    };
  };
in
pkgs.testers.runNixOSTest {
  name = "ledger-controller";

  nodes.on = node true;
  nodes.off = node false;

  testScript = ''
    ledger = "/var/lib/burrow/conary"
    env = f"env CONARY_LEDGER={ledger}"

    def ops(m):
        return [l.split(" ", 1) for l in m.succeed(f"cat {ledger}/ops.jsonl").splitlines()]

    def rerun_access(m):
        # As the next boot or switch runs it: more often here than
        # systemd's start limit lets a unit start in a row.
        m.succeed("systemctl reset-failed burrow-ledger-access.service")
        m.succeed("systemctl restart burrow-ledger-access.service")

    def nobody_else_reads_the_key():
        # Not burrow.user's group, not anyone, and not a producer, which
        # is in the controller's group.
        on.fail(f"runuser -u other -- cat {ledger}/key")
        on.fail(f"runuser -u nobody -- cat {ledger}/key")
        on.fail(f"systemd-run --wait --pipe --quiet -p User=nobody -p SupplementaryGroups=conary-flow cat {ledger}/key")
        on.succeed(f"runuser -u conary-flow -- test -r {ledger}/key")
        on.fail(f"runuser -u conary-flow -- test -w {ledger}/key")
        # The etags cache stays the writer's alone: the flow reads none, and
        # neither does burrow.user's group (other is in it).
        on.fail(f"runuser -u conary-flow -- ls {ledger}/etags")
        on.fail(f"runuser -u other -- ls {ledger}/etags")
        assert on.succeed(f"stat -c '%U %a' {ledger}/etags").strip() == "dev 700", "etags isn't widened"
        # Nor does what it holds name anyone.
        assert on.succeed(f"stat -c '%U %a' {ledger}/etags/h1").strip() == "dev 600"
        assert on.succeed(f"getfacl -cps {ledger}/etags {ledger}/etags/h1") == ""
        # The directory stats as 775 (its ACL's mask): still nobody else's to write.
        on.fail(f"runuser -u other -- touch {ledger}/x")
        on.fail(f"runuser -u nobody -- touch {ledger}/x")

    start_all()
    on.wait_for_unit("multi-user.target")
    off.wait_for_unit("multi-user.target")
    # Its ACL lines name files a ledger not set up yet doesn't have.
    on.fail("systemctl is-failed systemd-tmpfiles-setup.service")

    with subtest("the controller is a user of its own, with state only it can read"):
        on.succeed("id conary-flow")
        on.fail("id -nG dev | grep -w conary-flow")
        assert on.succeed("stat -c '%U %G %a' /var/lib/burrow/flow").strip() == "conary-flow conary-flow 700"
        on.fail("runuser -u dev -- ls /var/lib/burrow/flow")
        assert on.succeed("stat -c '%U %G %a' /var/cache/conary/flow").strip() == "conary-flow conary-flow 700"
        on.fail("runuser -u dev -- ls /var/cache/conary/flow")
        assert on.succeed("stat -c '%U %G %a' /var/cache/conary/sync").strip() == "dev users 700"
        on.fail("runuser -u conary-flow -- ls /var/cache/conary/sync")
        assert on.succeed("stat -c '%U %G %a' /run/conary-producers").strip() == "root conary-flow 710"

    with subtest("burrow.user can't open a producer's socket, and a flow worker can"):
        on.succeed("systemctl start producer.service")
        on.wait_for_unit("producer.service")
        on.wait_for_file("/run/conary-producers/test/p.sock")
        err = on.fail("runuser -u dev -- ${python} ${ask} 2>&1")
        assert "Permission denied" in err, err
        assert on.succeed("runuser -u conary-flow -- ${python} ${ask}") == "ok\n"
        # As a unit of the flow's runs: as its user, nothing more.
        assert on.succeed("systemd-run --wait --pipe --quiet -p User=conary-flow ${python} ${ask}") == "ok\n"
        assert on.succeed("stat -c '%U %G %a' /run/conary-producers").strip() == "root conary-flow 710"

    with subtest("on a ledger set up after it, the flow and burrow.user both sign"):
        on.succeed("systemctl start burrow-ledger@sam-r.service")
        # The key the first sync made gets the controller's access at once.
        on.wait_until_succeeds(f"runuser -u conary-flow -- test -r {ledger}/key", timeout=60)
        on.wait_for_unit("burrow-ledger-access.service")
        # Its next run, as the next boot or switch: the etags cache the
        # first sync made under the directory's default entries.
        rerun_access(on)
        # So the flow makes the merge bases, and burrow.user appends to them.
        on.succeed(f"rm {ledger}/merge-bases")
        for op in ["train-join", "train-step", "evidence", "train-leave"]:
            on.succeed(f"systemctl start flow@{op}.service")
        on.succeed("systemctl start burrow-ledger@sam-r.service")
        on.succeed(f"runuser -u dev -- {env} cn sign by-hand")
        assert ops(on) == [
            ["dev", "sam/r"],
            ["conary-flow", "train-join"], ["conary-flow", "train-step"],
            ["conary-flow", "evidence"], ["conary-flow", "train-leave"],
            ["dev", "sam/r"], ["dev", "by-hand"],
        ], ops(on)
        assert on.succeed(f"stat -c %U {ledger}/merge-bases").strip() == "conary-flow"
        assert on.succeed(f"tail -n1 {ledger}/merge-bases") == "by-hand base\n"
        # Everyone still reads the log; the key stays as it was made.
        on.succeed(f"runuser -u nobody -- cat {ledger}/ops.jsonl {ledger}/anchor")
        assert on.succeed(f"stat -c '%U %a' {ledger}/key").strip() == "dev 640", "the key's group bits are its ACL's mask"
        # Per-repository train locks under train/: created by either user,
        # shared by both, and still writable by both after burrow-ledger-access
        # runs again on boot or switch.
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-a flow-train-a")
        on.succeed(f"runuser -u dev -- {env} cn train repo-a dev-train-a")
        on.succeed(f"runuser -u dev -- {env} cn train repo-b dev-train-b")
        rerun_access(on)
        assert on.succeed(f"stat -c %U {ledger}/train {ledger}/train/repo-a.lock {ledger}/train/repo-b.lock") == "dev\n" * 3
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-a flow-train-a2")
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-b flow-train-b2")
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-c flow-train-c")
        on.succeed(f"runuser -u dev -- {env} cn train repo-c dev-train-c")
        on.succeed(f"runuser -u dev -- {env} cn train repo-e dev-train-e")
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-e flow-train-e")
        on.fail(f"runuser -u other -- sh -c 'echo x >>{ledger}/train/repo-a.lock'")
        on.fail(f"runuser -u other -- touch {ledger}/train/x")
        on.fail(f"runuser -u nobody -- touch {ledger}/train/x")
        nobody_else_reads_the_key()

    with subtest("on a ledger burrow.user had alone before, a switch lets the flow sign"):
        before = len(ops(on))
        on.succeed(f"setfacl -R -b {ledger} && chown -R dev {ledger} && chmod 600 {ledger}/key && chmod 644 {ledger}/ops.jsonl {ledger}/anchor {ledger}/merge-bases {ledger}/lock {ledger}/train/*.lock && chmod 700 {ledger}/etags && chmod 755 {ledger}/train")
        # And a lock the flow made, still its own, as an earlier build left it.
        on.succeed(f"chown conary-flow {ledger}/train/repo-c.lock")
        on.fail("systemctl start flow@before.service")
        on.fail(f"runuser -u conary-flow -- {env} cn train repo-a before-train")
        on.fail(f"runuser -u dev -- {env} cn train repo-c before-train")
        # As the first switch to it does.
        rerun_access(on)
        on.succeed("systemctl start flow@after.service")
        on.succeed("systemctl start burrow-ledger@sam-r.service")
        on.succeed("systemctl start flow@again.service")
        on.succeed(f"runuser -u dev -- {env} cn sign by-hand")
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-a after-train-a")
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-d after-train-d")
        on.succeed(f"runuser -u dev -- {env} cn train repo-d by-hand-train-d")
        on.succeed(f"runuser -u dev -- {env} cn train repo-c by-hand-train-c")
        assert on.succeed(f"stat -c %U {ledger}/train/repo-c.lock").strip() == "dev"
        assert ops(on)[before:] == [
            ["conary-flow", "after"], ["dev", "sam/r"],
            ["conary-flow", "again"], ["dev", "by-hand"],
            ["conary-flow", "after-train-a"], ["conary-flow", "after-train-d"],
            ["dev", "by-hand-train-d"], ["dev", "by-hand-train-c"],
        ], ops(on)[before:]
        nobody_else_reads_the_key()

    with subtest("a link the controller puts in the ledger leads its access nowhere"):
        # Files outside the ledger, root's and burrow.user's own, and the
        # ledger's key: the controller swaps a file it may write, and the
        # key, for links to them, and the access runs again as root.
        on.succeed("echo root >/var/lib/root-secret && chmod 600 /var/lib/root-secret")
        on.succeed("echo dev >/var/lib/dev-secret && chown dev /var/lib/dev-secret && chmod 600 /var/lib/dev-secret")
        as_flow = "runuser -u conary-flow -- sh -c"
        on.succeed(f"{as_flow} 'ln -sfn /var/lib/root-secret {ledger}/merge-bases'")
        on.succeed(f"{as_flow} 'ln -sfn {ledger}/key {ledger}/lock'")
        on.succeed(f"{as_flow} 'ln -s /var/lib/dev-secret {ledger}/.k && mv -fT {ledger}/.k {ledger}/key'")
        on.succeed(f"{as_flow} 'ln -sfn /var/lib/root-secret {ledger}/train/evil.lock'")
        on.succeed(f"{as_flow} 'ln -sfn {ledger}/key {ledger}/train/key.lock'")
        rerun_access(on)
        for f, owner in [("/var/lib/root-secret", "root"), ("/var/lib/dev-secret", "dev")]:
            assert on.succeed(f"stat -c '%U %a' {f}").strip() == f"{owner} 600", f
            assert on.succeed(f"getfacl -cps {f}") == "", f
            on.fail(f"runuser -u conary-flow -- cat {f}")
        # The links are burrow.user's now, and still links.
        assert on.succeed(f"stat -c '%U %F' {ledger}/merge-bases {ledger}/lock {ledger}/key {ledger}/train/evil.lock {ledger}/train/key.lock") == "dev symbolic link\n" * 5
        # The ledger as it was: the key back from the last sync's, and the
        # files the writers open in place made again.
        on.succeed(f"rm {ledger}/merge-bases {ledger}/lock {ledger}/key {ledger}/train/evil.lock {ledger}/train/key.lock")
        on.succeed(f"runuser -u dev -- sh -c 'head -c 32 /dev/urandom >{ledger}/key && chmod 600 {ledger}/key && touch {ledger}/lock {ledger}/merge-bases'")
        rerun_access(on)
        on.succeed("systemctl start flow@relinked.service")
        on.succeed(f"runuser -u dev -- {env} cn sign by-hand")
        assert ops(on)[-2:] == [["conary-flow", "relinked"], ["dev", "by-hand"]], ops(on)
        nobody_else_reads_the_key()

    def access_said(m):
        # What the access unit's last run said, and only that.
        m.succeed("journalctl --sync")
        run = m.succeed("systemctl show -p InvocationID --value burrow-ledger-access.service").strip()
        return m.succeed(f"journalctl -q -o cat _SYSTEMD_INVOCATION_ID={run}")

    with subtest("etags under train's name is never opened, and the train set aside is any directory"):
        as_flow = "runuser -u conary-flow -- sh -c"
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-a before-swap")
        on.succeed(f"{as_flow} 'mv {ledger}/train {ledger}/aside && mv {ledger}/etags {ledger}/train'")
        # As the next boot or switch, and the one after.
        for _ in range(2):
            rerun_access(on)
            assert on.succeed(f"stat -c '%U %a' {ledger}/train {ledger}/train/h1") == "dev 700\ndev 600\n"
            assert on.succeed(f"getfacl -cps {ledger}/train {ledger}/train/h1") == ""
            on.fail(f"runuser -u conary-flow -- ls {ledger}/train")
            on.fail(f"runuser -u conary-flow -- cat {ledger}/train/h1")
            # Nor can it move an answer out to a name it may write: it never gets in.
            on.fail(f"{as_flow} 'mv {ledger}/train/h1 {ledger}/merge-bases'")
            assert on.succeed(f"stat -c '%U %a' {ledger}/aside").strip() == "dev 700"
            assert on.succeed(f"getfacl -cps {ledger}/aside {ledger}/aside/*") == ""
            on.fail(f"runuser -u conary-flow -- ls {ledger}/aside")
        # Put back and reopened by its owner (aside was closed as an unshared
        # directory), the real train is shared again on the next run.
        on.succeed(f"mv {ledger}/train {ledger}/etags && mv {ledger}/aside {ledger}/train && chmod 755 {ledger}/train")
        rerun_access(on)
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-a after-swap")
        on.succeed(f"runuser -u dev -- {env} cn train repo-a after-swap-dev")
        assert ops(on)[-3:] == [["conary-flow", "before-swap"], ["conary-flow", "after-swap"], ["dev", "after-swap-dev"]], ops(on)

    with subtest("a train its owner kept private stays private, and the run says so"):
        on.succeed(f"setfacl -b {ledger}/train && chmod 700 {ledger}/train")
        rerun_access(on)
        assert "train: private to its owner" in access_said(on), access_said(on)
        assert on.succeed(f"stat -c '%U %a' {ledger}/train").strip() == "dev 700"
        assert on.succeed(f"getfacl -cps {ledger}/train") == ""
        on.fail(f"runuser -u conary-flow -- {env} cn train repo-a while-private")
        # Opened by its owner, it's shared on the next run.
        on.succeed(f"chmod 755 {ledger}/train")
        rerun_access(on)
        assert "private" not in access_said(on), access_said(on)
        on.succeed(f"runuser -u conary-flow -- {env} cn train repo-a opened")

    def reachable_entries():
        # Every entry outside a closed (dev 700, no-ACL) directory, plus
        # etags' answers: every non-shared directory is verified closed so
        # nothing below it is reachable without walking deeper.
        entries = [ledger]
        for parent in [ledger, f"{ledger}/train"]:
            for name in on.succeed(f"ls -A {parent}").splitlines():
                p = f"{parent}/{name}"
                entries.append(p)
                if p == f"{ledger}/train":
                    continue
                if on.succeed(f"stat -c %F {p}").strip() == "directory":
                    assert on.succeed(f"stat -c '%U %a' {p}").strip() == "dev 700", p
                    assert on.succeed(f"getfacl -cps {p}") == "", p
        entries.extend(f"{ledger}/etags/{name}" for name in on.succeed(f"ls -A {ledger}/etags").splitlines())
        return entries

    def keeps_nothing(uid, closed_nested):
        # Nothing reachable names it or is owned by it, every non-shared
        # directory is closed to dev 700 with no ACL, and by number (since
        # its user may be gone) it can't read the key, write the ledger, or
        # reach anything below directories it made.
        paths = " ".join(reachable_entries())
        assert f":{uid}:" not in on.succeed(f"getfacl -cpn {paths}"), uid
        assert uid not in on.succeed(f"stat -c %u {paths}").splitlines(), uid
        as_it = f"setpriv --reuid={uid} --regid={uid} --clear-groups"
        on.fail(f"{as_it} cat {ledger}/key")
        on.fail(f"{as_it} sh -c 'echo x >>{ledger}/ops.jsonl'")
        on.fail(f"{as_it} touch {ledger}/probe")
        on.fail(f"{as_it} sh -c 'echo x >>{ledger}/train/repo-a.lock'")
        on.fail(f"{as_it} touch {ledger}/train/probe")
        for nested_dir, nested_file in closed_nested:
            on.fail(f"{as_it} ls {nested_dir}")
            on.fail(f"{as_it} cat {nested_file}")
            on.fail(f"{as_it} sh -c 'echo x >>{nested_file}'")
            on.fail(f"{as_it} touch {nested_dir}/new")

    with subtest("an unprivileged flock on the ledger directory cannot block ACL enforcement or switches"):
        # Hold exclusive and shared flocks directly on the world-readable ledger
        # directory as the untrusted controllerUser and as nobody; root's
        # burrow-ledger-access must serialize on /run/burrow-ledger-access instead
        # and complete promptly without adding files to the ledger directory.
        before_entries = sorted(on.succeed(f"ls -A {ledger}").splitlines())
        on.succeed(f"runuser -u conary-flow -- sh -c 'exec 9<{ledger}; flock -x 9; echo $$ >/tmp/flow-flock.pid; exec sleep 300' </dev/null >/dev/null 2>&1 &")
        on.wait_for_file("/tmp/flow-flock.pid")
        try:
            on.succeed("timeout 15 systemctl reset-failed burrow-ledger-access.service && timeout 15 systemctl restart burrow-ledger-access.service")
        finally:
            on.succeed("kill $(cat /tmp/flow-flock.pid) 2>/dev/null || true; rm -f /tmp/flow-flock.pid")
        on.succeed(f"runuser -u nobody -- sh -c 'exec 9<{ledger}; flock -s 9; echo $$ >/tmp/nobody-flock.pid; exec sleep 300' </dev/null >/dev/null 2>&1 &")
        on.wait_for_file("/tmp/nobody-flock.pid")
        try:
            on.succeed("timeout 15 systemctl reset-failed burrow-ledger-access.service && timeout 15 systemctl restart burrow-ledger-access.service")
        finally:
            on.succeed("kill $(cat /tmp/nobody-flock.pid) 2>/dev/null || true; rm -f /tmp/nobody-flock.pid")
        assert sorted(on.succeed(f"ls -A {ledger}").splitlines()) == before_entries
        assert on.succeed("stat -c '%U %G %a' /run/burrow-ledger-access").strip() == "root root 700"
        locks = on.succeed("ls -A /run/burrow-ledger-access").splitlines()
        assert len(locks) == 1 and locks[0].endswith(".lock"), locks
        assert on.succeed(f"stat -c '%U %G %a' /run/burrow-ledger-access/{locks[0]}").strip() == "root root 600"
        on.fail("runuser -u conary-flow -- ls /run/burrow-ledger-access")
        on.fail("runuser -u nobody -- ls /run/burrow-ledger-access")

    with subtest("a controller changed or turned off keeps nothing"):
        old = on.succeed("id -u conary-flow").strip()
        # The flow renames the anchor in, creates a train lock, and makes
        # nested directories at the top level and under train, each holding a file.
        on.succeed("systemctl start flow@last.service")
        on.succeed(f"runuser -u conary-flow -- {env} cn train moved-repo last-train")
        on.succeed(f"runuser -u conary-flow -- sh -c 'mkdir -p {ledger}/x/y {ledger}/train/sub/nested && echo top >{ledger}/x/y/f && echo nested >{ledger}/train/sub/nested/f'")
        assert on.succeed(f"stat -c %U {ledger}/anchor").strip() == "conary-flow"
        assert on.succeed(f"stat -c %U {ledger}/train/moved-repo.lock").strip() == "conary-flow"
        on.succeed("/run/booted-system/specialisation/moved/bin/switch-to-configuration test")
        assert on.succeed("stat -c '%U %G %a' /var/cache/conary/flow").strip() == "conary-flow2 conary-flow2 700"
        new = on.succeed("id -u conary-flow2").strip()
        assert on.succeed(f"stat -c '%U %a' {ledger}/x {ledger}/train/sub") == "dev 700\ndev 700\n"
        assert on.succeed(f"getfacl -cps {ledger}/x {ledger}/train/sub") == ""
        on.succeed("systemctl start flow@moved.service")
        on.succeed(f"runuser -u conary-flow2 -- {env} cn train moved-repo moved-train")
        on.succeed(f"runuser -u conary-flow2 -- {env} cn train retired-repo flow2-train")
        on.succeed(f"runuser -u dev -- {env} cn train retired-repo dev-moved")
        assert ops(on)[-4:] == [
            ["conary-flow2", "moved"],
            ["conary-flow2", "moved-train"],
            ["conary-flow2", "flow2-train"],
            ["dev", "dev-moved"],
        ], ops(on)
        old_nested = [(f"{ledger}/x/y", f"{ledger}/x/y/f"), (f"{ledger}/train/sub/nested", f"{ledger}/train/sub/nested/f")]
        keeps_nothing(old, old_nested)
        for nested_dir, nested_file in old_nested:
            on.fail(f"runuser -u conary-flow2 -- ls {nested_dir}")
            on.fail(f"runuser -u conary-flow2 -- cat {nested_file}")
        on.succeed(f"runuser -u conary-flow2 -- sh -c 'mkdir -p {ledger}/x2/y2 {ledger}/train/sub2/nested2 && echo top2 >{ledger}/x2/y2/f && echo nested2 >{ledger}/train/sub2/nested2/f'")
        # A run with the new controller after its lock was made, as the
        # key's own unit may start one after the switch: so the lock below
        # has been through one either way.
        rerun_access(on)
        on.succeed(f"runuser -u conary-flow2 -- sh -c 'mkdir -p {ledger}/x3/y3 {ledger}/train/sub3/nested3 && echo top3 >{ledger}/x3/y3/f && echo nested3 >{ledger}/train/sub3/nested3/f'")
        on.succeed("/run/booted-system/specialisation/retired/bin/switch-to-configuration test")
        assert on.succeed("stat -c '%U %G %a' /var/cache/conary/flow").strip() == "dev users 700"
        on.succeed("systemctl start burrow-ledger@sam-r.service")
        on.succeed(f"runuser -u dev -- {env} cn train retired-repo dev-retired")
        assert ops(on)[-2:] == [["dev", "sam/r"], ["dev", "dev-retired"]], ops(on)
        all_nested = old_nested + [
            (f"{ledger}/x2/y2", f"{ledger}/x2/y2/f"),
            (f"{ledger}/train/sub2/nested2", f"{ledger}/train/sub2/nested2/f"),
            (f"{ledger}/x3/y3", f"{ledger}/x3/y3/f"),
            (f"{ledger}/train/sub3/nested3", f"{ledger}/train/sub3/nested3/f"),
        ]
        keeps_nothing(old, all_nested)
        keeps_nothing(new, all_nested)
        assert on.succeed(f"getfacl -cps {' '.join(reachable_entries())}") == ""
        assert on.succeed(f"stat -c '%U %a' {ledger}/key").strip() == "dev 600"
        assert on.succeed(f"stat -c '%U %a' {ledger}/train").strip() == "dev 755"
        # Made under train's default entries, it keeps the owning group's x
        # they gave it once a run with a controller set it, as a WRITABLE
        # file the flow made does; no write but its owner's.
        lock = on.succeed(f"stat -c '%U %a' {ledger}/train/retired-repo.lock").strip()
        assert lock == "dev 654", lock
        # Its ACL gone, etags is no wider than it was.
        assert on.succeed(f"stat -c '%U %a' {ledger}/etags").strip() == "dev 700"
        on.fail(f"runuser -u other -- ls {ledger}/etags")

    with subtest("with the option off, nothing changes"):
        off.wait_for_unit("burrow-ledger-access.service")
        off.succeed("systemctl start burrow-ledger@sam-r.service")
        off.succeed("systemctl start flow@by-dev.service")
        assert [o[0] for o in ops(off)] == ["dev", "dev"], ops(off)
        off.fail("id conary-flow")
        off.fail("test -e /run/conary-producers")
        off.fail("test -e /var/lib/burrow/flow")
        assert off.succeed(f"getfacl -cps {ledger} {ledger}/key") == ""
        assert off.succeed(f"stat -c '%U %a' {ledger}/key").strip() == "dev 600"
        off.succeed(f"runuser -u dev -- mkdir -m 700 {ledger}/train")
        rerun_access(off)
        assert access_said(off) == "", access_said(off)

    # The access unit's own tests that set ACLs on files, which a Nix
    # build's seccomp filter refuses (crates/burrow-conary's ledger_access
    # #[ignore]d ones), with the rest of ledger_access's, as a user, in a tmp
    # that takes ACLs: the library's test program, filtered to that module,
    # which fails here if the filter finds none.
    with subtest("the access unit's tests that set ACLs pass"):
        said = off.succeed("for t in ${accessTests}/bin/burrow_conary-*; do runuser -u dev -- $t --include-ignored ledger_access:: 2>&1 || exit 1; done")
        print(said)
        assert "test result: ok." in said and "ok. 0 passed" not in said, "no ledger_access test ran"
  '';
}
