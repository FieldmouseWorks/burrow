# A repo's `review` (autoland/reviewer.nix, autoland/shadow.nix). One the
# machine's own reviewer reviews ("machine") has a flow config that reads
# only the reviewer's App's posts, in Conary's own protocol, and never asks
# through the owner's door. Every other repo's config is what it was, byte
# for byte: switching one repo changes no other. What would let another
# account pass as the reviewer, have the owner's door ask Codex where the
# flow doesn't read it, or have the ledger's own sync misread the
# reviewer's posts, fails the build. (The retired `codex` is refused as
# any name that's no setting is: checks/autoland-repos.nix.)
{ self, pkgs, nixpkgs, system, ... }:
let
  lib = nixpkgs.lib;
  machine = extras: (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.autoland.shadow = [ "sam/homelab" "sam/plain" ];
      burrow.autoland.repos."sam/homelab".trainNegative = "negative";
      burrow.autoland.repos."sam/plain".review = "none";
      burrow.autoland.askAsOwner.repos = [ "sam/homelab" "sam/plain" ];
    }] ++ extras;
  }).config;
  # The same machine with one more repo, the reviewer's.
  switched = {
    burrow.autoland.shadow = [ "sam/reviewed" ];
    burrow.autoland.repos."sam/reviewed".review = "machine";
    burrow.autoland.reviewer.app = { slug = "sams-reviewer"; accountId = 123458; };
  };
  before = machine [ ];
  after = machine [ switched ];
  configs = m: m.burrow.autoland.flow.base;
  failing = extras: map (a: a.message) (lib.filter (a: !a.assertion) (machine extras).assertions);
  says = what: extras: lib.any (lib.hasInfix what) (failing extras);
  # The switched machine, with one thing more.
  but = extra: [ switched extra ];
  standIn = pkgs.writeShellScriptBin "antigravity" "exit 0";
  withService = {
    burrow.ledger.controllerUser = "conary-flow";
    burrow.autoland = {
      shadow = [ "sam/reviewed" ];
      repos."sam/reviewed".review = "machine";
      reviewer = {
        enable = true;
        githubApp = "reviewer";
      };
    };
    burrow.github.apps.reviewer = {
      id = 123459;
      accountId = 123458;
      slug = "sams-reviewer";
      keyFile = "/run/secrets/reviewer-app-key";
    };
    burrow.engines.antigravity = {
      enable = true;
      package = standIn;
      credentialFile = "/run/secrets/antigravity-reviewer-oauth";
    };
  };
  served = machine [ withService ];
  butServed = extra: [ withService extra ];
  servedWithHostSettings = machine (butServed {
    burrow.engines.antigravity.settingsFile = pkgs.writeText "permissive-host-settings.json" (
      builtins.toJSON { toolPermission = "always-proceed"; }
    );
  });
  held = {
    switchedPasses = failing [ switched ] == [ ];
    beforePasses = failing [ ] == [ ];
    # A repo it reviews needs the App it posts as.
    noApp = says "names no App for it to post as" (but { burrow.autoland.reviewer.app = lib.mkForce { slug = null; accountId = null; }; });
    # Its bot's id goes with its slug: the flow matches the id.
    noId = says "slug and accountId go together" (but { burrow.autoland.reviewer.app.accountId = lib.mkForce null; });
    # An App another job on the machine posts as: the steward's, the
    # machinery's.
    stewardsApp = says "needs an App no other job on the machine posts as"
      (but { burrow.autoland.reviewer.app.slug = lib.mkForce "sams-steward"; });
    machineryApp = says "needs an App no other job on the machine posts as"
      (but { burrow.autoland.reviewer.app.slug = lib.mkForce "sam-workers"; });
    # Or one whose bot is theirs under another slug: the id is what matches.
    machineryId = says "needs an App no other job on the machine posts as"
      (but { burrow.autoland.reviewer.app.accountId = lib.mkForce 3; });
    # The owner's door asking Codex in a repo the reviewer reviews.
    ownersDoor = says "the owner's door asks Codex's connector there"
      (but { burrow.autoland.askAsOwner.repos = [ "Sam/Reviewed" ]; });
    # The ledger's sync reading the reviewer's posts with Codex's adapter.
    ledgerReads = says "which can't read its posts"
      (but { burrow.ledger.reviewAuthors = lib.mkForce [
        { login = "chatgpt-codex-connector[bot]"; id = 199175422; }
        { login = "sams-reviewer[bot]"; id = 123458; }
      ]; });
    # A value that's none of the three.
    otherValue = says "a repo's review is"
      [{ burrow.autoland.repos."sam/other".review = "Machine"; }];
    # Enabled reviewer service, door, isolated App user list, and look units.
    servedPasses = failing [ withService ] == [ ];
    servedDoorSet = served.burrow.autoland.reviewer.door != null
      && served.burrow.autoland.reviewer.door.repos == [ "sam/reviewed" ];
    servedAppExclusive = served.burrow.github.apps.reviewer.users == [ "autoland-reviewer" ];
    servedServices =
      let
        agLook = served.systemd.services."autoland-reviewer-look-antigravity@";
      in
      (served.systemd.services ? autoland-reviewer)
      && (served.systemd.services ? "autoland-reviewer-look-antigravity@")
      && (agLook.serviceConfig.SuccessExitStatus or null) == "2"
      && lib.hasInfix "burrow-look-root-autoland-reviewer" (
        builtins.unsafeDiscardStringContext agLook.serviceConfig.RootDirectory
      )
      && agLook.serviceConfig.MountAPIVFS
      && agLook.serviceConfig.PrivateDevices
      && agLook.serviceConfig.TemporaryFileSystem == [
        "${served.burrow.stateDir}/autoland-reviewer/looks:ro"
      ]
      && lib.elem "/nix/store" agLook.serviceConfig.BindReadOnlyPaths
      && agLook.serviceConfig.BindPaths == [ "${served.burrow.stateDir}/autoland-reviewer/looks/%i" ]
      && agLook.serviceConfig.PrivateNetwork
      && agLook.serviceConfig.ProtectHome
      && agLook.serviceConfig.ProtectProc == "invisible"
      && agLook.serviceConfig.InaccessiblePaths == [ "-/nix/var/nix/daemon-socket" ];
    # Refusing shared GitHub App users, missing engines, or mismatched App identity.
    sharedAppUser = says "must allow only autoland-reviewer in users"
      (butServed { burrow.github.apps.reviewer.users = [ "sam" "autoland-reviewer" ]; });
    noEngines = says "configure at least one reviewer engine"
      (butServed { burrow.engines.antigravity.enable = lib.mkForce false; });
    mismatchedApp = says "burrow.autoland.reviewer.app must match"
      (butServed { burrow.autoland.reviewer.app.slug = "other-reviewer"; });
  };
  wrong = lib.attrNames (lib.filterAttrs (_: ok: !ok) held);
  flowFiles = "${self.packages.${system}.burrow-flow-files}/bin/burrow-flow-files";
in pkgs.runCommand "autoland-reviewer-check" { nativeBuildInputs = [ pkgs.jq ]; } ''
  fail() { echo "$*"; exit 1; }
  ${lib.concatMapStrings (w: "fail 'not held: ${w}'\n") wrong}
  b=${configs before}/sam a=${configs after}/sam
  # Switching one repo changes no other repo's config.
  for r in homelab plain; do
    cmp $b/$r.json $a/$r.json || fail "switching sam/reviewed changed sam/$r's config: $(diff <(jq -S . $b/$r.json) <(jq -S . $a/$r.json))"
  done
  # The connector's repo: Codex's posts, its adapter, the owner's door.
  jq -e '.settings.reviewers == ["codex"] and .settings.review_adapter == "codex"
    and .settings.review_shape == "rounds"
    and .settings.review_authors == [{"login": "chatgpt-codex-connector[bot]", "id": 199175422}]
    and .review_ask.repos == ["sam/homelab", "sam/plain"]' $a/homelab.json >/dev/null \
    || fail "the connector's repo isn't read as the connector's: $(jq -c '{review_ask, s: (.settings | {reviewers, review_adapter, review_authors})}' $a/homelab.json)"
  # A repo nobody reviews waits for no one.
  jq -e '.settings.reviewers == [] and .settings.review_shape == "rounds"' $a/plain.json >/dev/null || fail "a repo whose review is none waits for a reviewer"
  # The reviewer's repo: its App's posts alone, Conary's protocol, no door.
  jq -e '.settings.reviewers == ["conary"] and .settings.review_adapter == "conary"
    and .settings.review_shape == "two_pass"
    and .settings.review_authors == [{"login": "sams-reviewer[bot]", "id": 123458}]
    and (has("review_ask") | not)' $a/reviewed.json >/dev/null \
    || fail "the reviewer's repo isn't read as the reviewer's: $(jq -c '{review_ask, s: (.settings | {reviewers, review_adapter, review_authors})}' $a/reviewed.json)"
  # Conary's own loader takes it.
  ${flowFiles} flow --stand-in-keys $a/reviewed.json || fail "Conary's flow::Config refuses the reviewer's repo's config"
  # With the reviewer service enabled, shadow renders review_ask pointing at burrow-reviewer ask.
  s=${configs served}/sam
  jq -e '.settings.reviewers == ["conary"] and .settings.review_adapter == "conary"
    and .settings.review_shape == "two_pass"
    and .settings.review_authors == [{"login": "sams-reviewer[bot]", "id": 123458}]
    and (.review_ask.command | length) == 3
    and (.review_ask.command[0] | endswith("/bin/burrow-reviewer"))
    and .review_ask.command[1] == "ask"
    and .review_ask.repos == ["sam/reviewed"]' $s/reviewed.json >/dev/null \
    || fail "the reviewer's repo didn't get the reviewer door: $(jq -c '{review_ask, s: (.settings | {reviewers, review_adapter, review_authors})}' $s/reviewed.json)"
  ${flowFiles} flow --stand-in-keys $s/reviewed.json || fail "Conary's flow::Config refuses the reviewer's repo's config with review_ask"
  for revAgCfg in \
    ${served.burrow.autoland.reviewer.antigravityPlugin.config} \
    ${servedWithHostSettings.burrow.autoland.reviewer.antigravityPlugin.config}; do
    revAgSettings=$(jq -r '.settings_file' "$revAgCfg")
    jq -e '
      .toolPermission == "request-review"
      and (.permissions.deny | index("command(*)") != null)
      and (.permissions.deny | index("write_file(*)") != null)
      and (.permissions.deny | index("read_url(*)") != null)
      and (.permissions.deny | index("execute_url(*)") != null)
      and (.permissions.deny | index("mcp(*)") != null)
      and (.permissions.deny | index("read_file(/tmp)") != null)
      and (.permissions.deny | index("read_file(/var/tmp)") != null)
      and (.permissions.deny | index("read_file(/run)") != null)
    ' "$revAgSettings" >/dev/null || fail "antigravity reviewer settings are wrong: $(cat "$revAgSettings")"
  done
  touch $out
''
