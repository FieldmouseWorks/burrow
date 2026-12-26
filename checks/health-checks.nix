# Unit-style checks for burrow.health's mounts, clock, kernel-crash,
# network-driver, checkTimeouts, and ops sysctl/health wiring.
{ self, pkgs, ... }:
let
  inherit (pkgs) lib;
  host =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          fileSystems."/data" = {
            device = "rpool/safe/data";
            fsType = "zfs";
            options = [ "nofail" ];
          };
          fileSystems."/var/lib/t3" = {
            device = "/data/t3";
            fsType = "none";
            options = [ "bind" ];
          };
          fileSystems."/backup" = {
            device = "backup/data";
            fsType = "zfs";
            options = [ "noauto" ];
          };
          fileSystems."/tmp/ephemeral" = {
            device = "tmpfs";
            fsType = "tmpfs";
          };
          burrow.health.required = [ "mounts" ];
          burrow.health.checkTimeouts = {
            mounts = 15;
            clock = 5;
          };
        }
      ];
    }).config;

  # Stand-ins so each check runs hermetically in the Nix sandbox and is proven
  # to fail on the bug it targets.
  findmnt = pkgs.writeShellScriptBin "findmnt" ''
    [ "$1" = "--mountpoint" ] || exit 2
    grep -qxF "$2" "$MOUNTED"
  '';
  curl = pkgs.writeShellScriptBin "curl" ''
    [ -n "''${FAKE_DATE:-}" ] || exit 7
    printf 'HTTP/2 200\r\ndate: %s\r\n\r\n__TIMING__ 0.02 0.04\n' "$FAKE_DATE"
  '';
  uname = pkgs.writeShellScriptBin "uname" ''
    printf '%s\n' "''${FAKE_KERNEL:-6.12.9-test}"
  '';
  lspci = pkgs.writeShellScriptBin "lspci" ''
    printf '03:00.0 Network controller: Acme NIC 9000\n'
  '';

  wrap =
    name: script: extraBins:
    pkgs.writeShellScript "test-${name}" ''
      export PATH=${
        lib.makeBinPath (
          extraBins
          ++ (with pkgs; [
            coreutils
            gnugrep
            gnused
            gawk
            findutils
          ])
        )
      }
      ${script}
    '';

  mountsCheck = wrap "mounts" host.burrow.health.checks.mounts [ findmnt ];
  clockCheck = wrap "clock" host.burrow.health.checks.clock [ curl ];
  crashCheck = wrap "kernel-crash" host.burrow.health.checks.kernel-crash [ uname ];
  nicCheck = wrap "network-driver" host.burrow.health.checks.network-driver [ lspci ];
  health = host.environment.etc."burrow/health".source;
in
assert host.burrow.health.explains.clock == [ "check:github" ];
assert host.boot.kernel.sysctl."kernel.panic" == 10;
assert host.boot.kernel.sysctl."kernel.panic_on_oops" == 1;
assert host.boot.kernel.sysctl."fs.inotify.max_user_watches" == 524288;
assert host.boot.kernel.sysctl."vm.max_map_count" == 1048576;
assert host.systemd.settings.Manager.DefaultLimitNOFILE == "65536:1048576";
assert host.environment.etc ? "systemd/user.conf.d/50-burrow-nofile.conf";
assert host.burrow.health.checks ? watchdog-runtime;
assert host.burrow.health.checks ? oomd;
assert host.burrow.health.checks ? watchers;
assert host.burrow.health.checks ? kvm;
assert lib.hasInfix "per_url=1" host.burrow.health.checks.clock;
assert lib.hasInfix "+ 3 ))" host.burrow.health.checks.clock;
pkgs.runCommand "health-checks" { } ''
  # 1. mounts: checks /data and bind-mount /var/lib/t3, skips /backup (noauto) and /tmp/ephemeral (tmpfs).
  export MOUNTED=$PWD/mounted
  printf '/data\n/var/lib/t3\n' >"$MOUNTED"
  ${mountsCheck}

  printf '/data\n' >"$MOUNTED"
  if ${mountsCheck} 2>err; then echo "mounts should fail when bind mount missing"; exit 1; fi
  grep -q '/var/lib/t3' err

  # 2. clock: passes within skew, fails when skewed beyond maxSkewSeconds,
  # and stays neutral (exit 0) when unreachable so explains.clock never excuses GitHub.
  FAKE_DATE="$(date -u -R)" ${clockCheck}
  if FAKE_DATE="$(date -u -d '120 seconds ago' -R)" ${clockCheck} 2>err; then
    echo "clock should fail on 120s skew"; exit 1
  fi
  grep -q 'clock skew' err
  ${clockCheck}

  # 3. kernel-crash: ignores other kernels, fails on both ERST (<ts>/dmesg.txt)
  # and EFI (<ts>/<count>/dmesg.txt) dumps matching running kernel.
  export BURROW_PSTORE_DIR=$PWD/pstore
  mkdir -p "$BURROW_PSTORE_DIR/1700000100"
  printf '[1.0] Not tainted 6.11.0-other #1\n[1.1] Kernel panic - old\n' >"$BURROW_PSTORE_DIR/1700000100/dmesg.txt"
  ${crashCheck}

  mkdir -p "$BURROW_PSTORE_DIR/1700000200/1"
  printf '[2.0] Tainted: G W 6.12.9-test #1\n[2.1] BUG: efi null pointer dereference\n' >"$BURROW_PSTORE_DIR/1700000200/1/dmesg.txt"
  if ${crashCheck} 2>err; then echo "kernel-crash should fail on matching EFI pstore dump"; exit 1; fi
  grep -q 'BUG: efi null pointer dereference' err

  rm -rf "$BURROW_PSTORE_DIR/1700000200"
  mkdir -p "$BURROW_PSTORE_DIR/1700000300"
  printf '[3.0] Not tainted 6.12.9-test #1\n[3.1] Oops: erst crash\n' >"$BURROW_PSTORE_DIR/1700000300/dmesg.txt"
  if ${crashCheck} 2>err; then echo "kernel-crash should fail on matching ERST pstore dump"; exit 1; fi
  grep -q 'Oops: erst crash' err

  # 4. network-driver: passes when NIC has driver, fails when class 0x02* has none.
  export BURROW_PCI_DIR=$PWD/pci
  mkdir -p "$BURROW_PCI_DIR/0000:03:00.0" "$BURROW_PCI_DIR/0000:04:00.0"
  echo 0x020000 >"$BURROW_PCI_DIR/0000:03:00.0/class"
  ln -s /dev/null "$BURROW_PCI_DIR/0000:03:00.0/driver"
  echo 0x030000 >"$BURROW_PCI_DIR/0000:04:00.0/class"
  ${nicCheck}

  rm "$BURROW_PCI_DIR/0000:03:00.0/driver"
  if ${nicCheck} 2>err; then echo "network-driver should fail on unbound NIC"; exit 1; fi
  grep -q 'Acme NIC 9000' err

  # 5. burrow-health --json emits valid JSON and surfaces checkTimeouts from health.json
  # (mounts is required and missing in the sandbox, so its configured timeout 15 is asserted).
  ${health} --json >report.json
  ${lib.getExe pkgs.jq} -e '
    .healthy == false
    and (.checks | length == 1)
    and .checks[0].name == "mounts"
    and .checks[0].ok == false
    and .checks[0].timeout == 15
  ' report.json >/dev/null

  touch $out
''
