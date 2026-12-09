# The flow configurations (autoland/shadow.nix): one for each shadowed repo,
# at its lowercased name, the one conaryd lands it with. Each config holds
# every setting the pinned Conary's schema lists but those left to its
# defaults (`defaulted`, each with why), and Conary refuses any other: the
# repo's settings, its overrides found whatever their case, in seconds,
# trusting its authors and its bots (the machinery's App only where there is
# one), with evidence only where the repo has a train negative. The
# machine's cn loads each as it's built (here the stand-in, which takes
# any), so each, and the machine's class policy, is read here by Conary's
# own loaders (crates/burrow-conary's burrow-flow-files), which refuse a key Conary doesn't
# know or a value of the wrong type. A flow config or policy set by hand
# beside the rendered ones is refused. The steward's units, and the shadow's
# own beside its passes, are gone (burrow#1310).
{ self, pkgs, nixpkgs, system, ... }:
let
  lib = nixpkgs.lib;
  base = machinery: (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.autoland.shadow = [ "Sam/HomeLab" "sam/plain" ];
      burrow.autoland.repos."sam/homelab" = { trainNegative = "negative"; trainSize = 3; };
      burrow.autoland.repos."sam/plain" = {
        settleDelay = 2; review = "none"; proofSlots = 1;
        proofRuns.gate = "make check"; proofBuilds.vm = "checks.x86_64-linux.vm";
      };
      burrow.github.machinery = lib.mkIf (!machinery) (lib.mkForce null);
      # A stage label renamed: the flow's must follow it, not Conary's default.
      burrow.autoland.labels.waiting.ci.name = "waiting: checks";
    }];
  }).config;
  machine = base true;
  units = machine.systemd.services;
  configs = machine.burrow.autoland.flow.base;
  # The flow config of each machine's homelab and plain, as JSON.
  read = m: let dir = m.burrow.autoland.flow.base;
    in { homelab = "${dir}/sam/homelab.json"; plain = "${dir}/sam/plain.json"; };
  withApp = read machine;
  noApp = read (base false);
  # With a controller of its own (burrow.ledger.controllerUser), the flow
  # runs as it, on state of its own.
  controlled = (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.autoland.shadow = [ "sam/plain" ];
      burrow.ledger.controllerUser = "conary-flow";
    }];
  }).config;
  # Someone else's user as the controller is refused, and so is a
  # producer's wiring with no controller at all.
  taken = (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.autoland.shadow = [ "sam/plain" ];
      burrow.ledger.controllerUser = "burrow-events";
    }];
  }).config;
  failed = map (a: a.message) (lib.filter (a: !a.assertion) taken.assertions);
  uncontrolled = builtins.tryEval (builtins.deepSeq (machine.burrow.ledger.flow.producer "x") true);
  # A machine with another owner and customized waiting labels: every stage
  # name in labels.nix must flow into settings.stage_labels, including the
  # default owner label `waiting: ${owner}`.
  customLabels = (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.owner = lib.mkForce "Alice";
      burrow.autoland.shadow = [ "sam/plain" ];
      burrow.autoland.labels.waiting = {
        review.name = "stage: review";
        fix.name = "stage: fix";
        ci.name = "stage: CI";
        proofSlot.name = "stage: proof slot";
        proof.name = "stage: machine checks";
        releaseAge.name = "stage: release age";
        train.name = "stage: train";
        merge.name = "stage: merge";
        base.name = "stage: base branch";
      };
    }];
  }).config;
  customPlain = "${customLabels.burrow.autoland.flow.base}/sam/plain.json";
  # Non-default flow settings: settled_context, disputed_p2 (both machine
  # default and per-repo override), renovate_run, and renovate_lock_wait
  # (matched to renovate-sweep's own config).
  customFlow = (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.autoland = {
        shadow = [ "sam/homelab" "sam/plain" ];
        context = "custom/settled";
        disputedP2 = "judge";
        repos."sam/homelab".trainNegative = "negative";
        repos."sam/plain".disputedP2 = "block";
      };
      burrow.updates.renovate = {
        runTimeoutSeconds = 5400;
        lockWait = {
          pass = 1800;
          asks = 2;
          standing = 10800;
          releases = 2;
          releaseGap = 300;
        };
      };
      burrow.events.handlers.renovate-sweep.gap = 15;
    }];
  }).config;
  customFlowHomelab = "${customFlow.burrow.autoland.flow.base}/sam/homelab.json";
  customFlowPlain = "${customFlow.burrow.autoland.flow.base}/sam/plain.json";
  customSweep = lib.head (lib.splitString " " customFlow.systemd.services.renovate-sweep.serviceConfig.ExecStart);
  # The flow's label for each of its stages (Conary's StageLabels, by its
  # keys) is burrow's own for that stage (autoland/labels.nix), so the flow
  # puts on the labels the steward and proj read.
  expectedStageLabels = m: let
    w = m.burrow.autoland.labels.waiting;
  in {
    review = w.review.name;
    fix = w.fix.name;
    ci = w.ci.name;
    proof_slot = w.proofSlot.name;
    proof = w.proof.name;
    release_age = w.releaseAge.name;
    train = w.train.name;
    merge = w.merge.name;
    owner = w.owner.name;
    base = w.base.name;
  };
  expectedWaitingStages = [
    "base" "ci" "fix" "merge" "owner" "proof" "proofSlot" "releaseAge" "review" "train"
  ];
  keys = {
    top = [ "evidence" "plugins" "settings" "trusted_authors" ];
    evidence = [ "fresh" "negative" "require" "signer" ];
  };
  # The settings burrow leaves to Conary's defaults, each with why and the
  # default it relies on. A config has every other key of Settings, as the
  # pinned Conary's own schema (`burrow-flow-files schema`) lists them, not
  # a list written here, and the pin's default for each of these is the one
  # held here: a pin follow that adds a setting, or changes the default of
  # one left to it, fails this check until burrow renders it or says here
  # why the new default is burrow's too. Conary's defaults name no machine
  # (Conary#381), so the engines a judge is owed for and the bots' addresses
  # are the steward's own.
  defaulted = {
    default_priority = { default = "medium"; why = "the steward's one priority is its first label: an unlabelled PR is at Conary's medium"; };
    deferred = {
      default = { attempts = 3; checks = { }; run_timeout = 21600; start_timeout = 900; };
      why = "the steward defers no check until review is ready, and Conary's default defers none";
    };
    fix_growth = { default = null; why = "the steward hands no PR over for what its fix rounds add, nor does Conary's default"; };
    judge_key = { default = null; why = "a seal key is named by its file, never written in the config"; };
    major_key = { default = null; why = "a seal key is named by its file, never written in the config"; };
    judge_key_file = { default = null; why = "only a machine with the judge's seal has one, and the example has none"; };
    review_blocks = { default = "p2"; why = "two-pass reviews block at Conary's P2 default (P3 goes to the follow-up issue); rounds ignores it"; };
  };
  wiring = {
    # The reviewer's protocol, as `cn` is told it, on every writer of the
    # ledger: conaryd's from this env. Without it `cn` reads the
    # connector's posts as Conary's markers.
    reviewAdapter = machine.burrow.ledger.env.CONARY_REVIEW_ADAPTER or null == "codex";
    # The steward's units and the shadow's beside them are gone
    # (burrow#1310), and nothing else has their names.
    noSteward = lib.all (u: !(units ? ${u})) [ "autoland" "autoland@" "autoland-continue" "autoland-continue@" "autoland-shadow@" ];
    # And its Python with them, the last of it Renovate's lock-file wait,
    # now renovate-sweep's own (crates/burrow-deps).
    noStewardPython = lib.attrNames (lib.filterAttrs (n: _: lib.hasSuffix ".py" n) (builtins.readDir ../modules/autoland))
      == [ ];
    # A red-fix branch of the machine's own is taken: nothing else holds
    # a copy of it any more.
    redFixOwn = refused [{ burrow.autoland.redFixBranch = "fix/red-"; }] == [ ];
    controlledHolds = lib.all (a: a.assertion) controlled.assertions;
    taken = lib.any (lib.hasInfix "burrow-events is already someone else's") failed;
    producerNeedsController = !uncontrolled.success && controlled.burrow.ledger.flow.controller == "conary-flow"
      && machine.burrow.ledger.flow.controller == null;
    # Conary's token command, conaryd's: gh-token's, with the App's key.
    token = builtins.match "/nix/store/[^ ]+/bin/gh-token token --app-id 123456 --slug sams-steward --bare" machine.burrow.autoland.flow.token != null
      && lib.any (lib.hasPrefix "app-key:") machine.burrow.autoland.flow.credentials;
    waitingStagesMapped = builtins.attrNames machine.burrow.autoland.labels.waiting == expectedWaitingStages;
  };
  wrong = lib.attrNames (lib.filterAttrs (_: ok: !ok) wiring);
  # A flow config or policy beside burrow's, in the machine's environment or
  # a unit's, fails the build; the rendered ones a unit carries don't.
  refused = modules: map (a: a.message) (lib.filter (a: !a.assertion)
    (self.nixosConfigurations.example.extendModules { inherit modules; }).config.assertions);
  says = what: lib.any (m: lib.hasInfix what m && lib.hasInfix "set by hand" m);
  handWritten = {
    renderedPasses = !(lib.any (lib.hasInfix "set by hand") (map (a: a.message) (lib.filter (a: !a.assertion) machine.assertions)));
    flowVariable = says "environment.variables.CONARY_FLOW_CONFIG"
      (refused [{ environment.variables.CONARY_FLOW_CONFIG = "/etc/conary/flow.json"; }]);
    flowUnit = says "systemd.services.conary-flow.environment.CONARY_FLOW_CONFIG" (refused [{
      burrow.autoland.shadow = [ "sam/plain" ];
      systemd.services.conary-flow.environment.CONARY_FLOW_CONFIG = "/etc/conary/flow.json";
    }]);
    # A unit handed a repo's rendered config, as the flow's own may be.
    renderedFlowPasses = !(lib.any (lib.hasInfix "set by hand") (refused [({ config, ... }: {
      burrow.autoland.shadow = [ "sam/plain" ];
      systemd.services.conary-flow.environment.CONARY_FLOW_CONFIG = "${config.burrow.autoland.flowConfigs}/sam/plain.json";
    })]));
    policyUnit = says "systemd.services.conary-mine.environment.CONARY_POLICY"
      (refused [{ systemd.services.conary-mine.environment.CONARY_POLICY = "/etc/conary/policy.json"; }]);
  };
  unrefused = lib.attrNames (lib.filterAttrs (_: ok: !ok) handWritten);
  flowFiles = "${self.packages.${system}.burrow-conary}/bin/burrow-flow-files";
  policy = machine.burrow.ledger.env.CONARY_POLICY;
in pkgs.runCommand "autoland-shadow-check" { nativeBuildInputs = [ pkgs.jq ]; } ''
  fail() { echo "$*"; exit 1; }
  ${lib.concatMapStrings (w: "fail 'the flow configs' wiring is wrong: ${w}'\n") wrong}
  ${lib.concatMapStrings (w: "fail 'a Conary file set by hand beside the rendered ones is not refused: ${w}'\n") unrefused}
  [ "$(cd ${configs} && find . -type l -o -type f | sort | tr '\n' ' ')" = "./sam/homelab.json ./sam/plain.json " ] \
    || fail "configs aren't each shadowed repo's, lowercased: $(cd ${configs} && find . -type l -o -type f)"
  ${flowFiles} schema > schema.json || fail "burrow-flow-files can't print the pinned Conary's flow schema"
  jq -e --argjson d '${builtins.toJSON (lib.attrNames defaulted)}' \
    '(."$defs".Settings.properties | keys) as $s | ($d - $s) == [] and ($s | length) > ($d | length)' schema.json >/dev/null \
    || fail "a setting left to Conary's default isn't one of the pin's: $(jq -c '."$defs".Settings.properties | keys' schema.json)"
  jq -e --argjson d '${builtins.toJSON (lib.mapAttrs (_: e: e.default) defaulted)}' \
    '.properties.settings.default as $p | [$d | to_entries[] | .key as $k | select(($p | has($k) | not) or $p[$k] != .value)] == []' schema.json >/dev/null \
    || fail "the pin's default changed for a setting left to it: $(jq -c --argjson d '${builtins.toJSON (lib.mapAttrs (_: e: e.default) defaulted)}' '.properties.settings.default as $p | [$d | to_entries[] | select($p[.key] != .value) | {key, held: .value, pin: $p[.key]}]' schema.json)"
  jq -c --argjson d '${builtins.toJSON (lib.attrNames defaulted)}' \
    '{settings: ((."$defs".Settings.properties | keys) - $d), stages: (."$defs".StageLabels.properties | keys), lock_wait: (."$defs".RenovateLockWait.properties | keys)}' schema.json > pinned.json
  check_rendered_keys() {
    jq -e --argjson k '${builtins.toJSON keys}' --slurpfile p pinned.json '
      (keys == $k.top) and (.settings | keys == $p[0].settings)
      and (.settings.stage_labels | keys == $p[0].stages)
      and (.settings.renovate_lock_wait | keys == $p[0].lock_wait)
      and (.evidence == null or (.evidence | keys == $k.evidence))' "$1" >/dev/null
  }
  for f in ${withApp.homelab} ${withApp.plain} ${noApp.plain} ${customPlain} ${customFlowHomelab} ${customFlowPlain}; do
    check_rendered_keys "$f" \
      || fail "$f's keys aren't the pinned Conary's, but for those left to its defaults: $(jq -c --slurpfile p pinned.json '{top: keys, missing: ($p[0].settings - (.settings | keys)), extra: ((.settings | keys) - $p[0].settings), stages: (.settings.stage_labels | keys), lock_wait: (.settings.renovate_lock_wait | keys)}' $f)"
  done
  for f in ${withApp.homelab} ${withApp.plain} ${noApp.plain} ${customPlain}; do
    # The settings the pin's defaults changed, at what the old code did:
    # the connector's protocol, and the steward's red-fix branch.
    jq -e '.settings.review_adapter == "codex" and .settings.review_shape == "rounds" and .settings.red_fix_branch == "autoland/red-"' $f >/dev/null \
      || fail "$f's reviewer protocol or red-fix branch isn't burrow's: $(jq -c '.settings | {review_adapter, red_fix_branch}' $f)"
  done
  for f in ${withApp.homelab} ${withApp.plain} ${noApp.plain}; do
    jq -e --argjson want '${builtins.toJSON (expectedStageLabels machine)}' \
      '.settings.stage_labels == $want and .settings.stage_labels.ci == "waiting: checks" and .settings.stage_labels.owner == "waiting: Sam"' $f >/dev/null \
      || fail "$f stage_labels differ from labels.nix: $(jq -c .settings.stage_labels $f)"
  done
  jq -e --argjson want '${builtins.toJSON (expectedStageLabels customLabels)}' \
    '.settings.stage_labels == $want and .settings.stage_labels.owner == "waiting: Alice"' ${customPlain} >/dev/null \
    || fail "custom stage_labels differ from labels.nix: $(jq -c .settings.stage_labels ${customPlain})"
  jq -e '.evidence.negative == "negative" and .settings.train and .settings.train_size == 3' ${withApp.homelab} >/dev/null \
    || fail "homelab's overrides (its train, negative and train size) are lost to its name's case"
  jq -e '.evidence == null and (.settings.train | not)' ${withApp.plain} >/dev/null || fail "plain has evidence with no train negative"
  jq -e '.settings.settle_delay == 120 and .settings.reviewers == [] and .settings.proof_slots == 1
    and .settings.proofs == {gate: {Run: [.settings.proofs.gate.Run[0], "-c", "make check"]}, vm: {Build: "checks.x86_64-linux.vm"}}
    and .settings.review_authors == [{"login": "chatgpt-codex-connector[bot]", "id": 199175422}] and .settings.people == [{"login": "sam", "id": 1}]
    and .settings.flow_authors == [.settings.verdict_authors[0]]
    and .settings.flow_authors == [{"login": "sams-steward[bot]", "id": 123457}]
    and .settings.judge_engines == []
    and .settings.priority_labels == {first: "high"}
    and .settings.stall_after == {high: 1800, medium: 7200, low: 7200}
    and .settings.bot_emails == ["49699333+dependabot[bot]@users.noreply.github.com"]
    and .settings.settled_context == "review-settled"
    and .settings.disputed_p2 == "block"
    and .settings.renovate_run == 7200
    and .settings.renovate_lock_wait == {event_gap: 20, pass: 3600, asks: 3, standing: 21600, releases: 3, release_gap: 600}' \
    ${withApp.plain} >/dev/null || fail "plain's settings aren't the steward's: $(jq -c .settings ${withApp.plain})"
  jq -e '.settings.settled_context == "custom/settled"
    and .settings.disputed_p2 == "judge"
    and .settings.renovate_run == 5400
    and .settings.renovate_lock_wait == {event_gap: 15, pass: 1800, asks: 2, standing: 10800, releases: 2, release_gap: 300}' \
    ${customFlowHomelab} >/dev/null || fail "custom flow settings did not propagate: $(jq -c .settings ${customFlowHomelab})"
  jq -e '.settings.disputed_p2 == "block"' ${customFlowPlain} >/dev/null \
    || fail "per-repo disputedP2 override did not propagate: $(jq -c .settings.disputed_p2 ${customFlowPlain})"
  sweepConfig=$(grep -aoE "/nix/store/[a-z0-9]{32}-renovate-sweep\.json" ${customSweep} | head -1)
  [ -n "$sweepConfig" ] || fail "no config found in custom renovate-sweep wrapper"
  jq -e '.renovateRun == 5400 and .lockWait == {eventGap: 15, pass: 1800, asks: 2, standing: 10800, releases: 2, releaseGap: 300}' \
    "$sweepConfig" >/dev/null || fail "custom renovate-sweep config does not match flow settings: $(cat "$sweepConfig")"
  jq -e '.trusted_authors == [{"login": "sam", "id": 1}, {"login": "dependabot[bot]", "id": 49699333}, {"login": "renovate[bot]", "id": 29139614}, {"login": "sam-workers[bot]", "id": 3}]
    and .settings.verdict_authors == [{"login": "sams-steward[bot]", "id": 123457}, {"login": "sam-workers[bot]", "id": 3}] and .settings.job_login == {"login": "sam-workers[bot]", "id": 3}' ${withApp.plain} >/dev/null \
    || fail "with a machinery App, not the steward's authors, bots and verdict authors: $(jq -c '{trusted_authors, verdict_authors: .settings.verdict_authors}' ${withApp.plain})"
  jq -e '.trusted_authors == [{"login": "sam", "id": 1}, {"login": "dependabot[bot]", "id": 49699333}, {"login": "renovate[bot]", "id": 29139614}] and .settings.people == [{"login": "sam", "id": 1}]
    and .settings.verdict_authors == [{"login": "sams-steward[bot]", "id": 123457}, {"login": "sam", "id": 1}] and .settings.job_login == null' ${noApp.plain} >/dev/null \
    || fail "without one, not the steward's authors, bots and verdict authors: $(jq -c '{trusted_authors, verdict_authors: .settings.verdict_authors}' ${noApp.plain})"
  # Conary's own types: the configs rendered, and the class policy. The
  # loader reads each key a config names by its file (renovate-sweep's, as
  # the example runs it), which only the machine has: a stand-in here.
  for f in ${withApp.homelab} ${withApp.plain} ${noApp.plain}; do
    jq -e '.settings.major_key_file == "/run/autoland-flow-keys/major-seal"' $f >/dev/null \
      || fail "$f doesn't name renovate-sweep's key by its file"
  done
  ${flowFiles} flow --stand-in-keys ${withApp.homelab} ${withApp.plain} ${noApp.plain} ${customPlain} ${customFlowHomelab} ${customFlowPlain} || fail "Conary's flow::Config refuses a rendered config"
  ${flowFiles} policy ${policy} || fail "Conary's Policy refuses the machine's class policy"
  # Negative check: leaving any rendered settings key or renovate_lock_wait
  # key to Conary's default (missing from the rendered config) fails the
  # rendered-keys check.
  for key in $(jq -r '.settings[]' pinned.json); do
    jq --arg k "$key" 'del(.settings[$k])' ${withApp.homelab} > missing.json
    if check_rendered_keys missing.json; then
      fail "leaving settings.$key to Conary's default passed autoland-shadow check"
    fi
  done
  for key in $(jq -r '.lock_wait[]' pinned.json); do
    jq --arg k "$key" 'del(.settings.renovate_lock_wait[$k])' ${withApp.homelab} > missing.json
    if check_rendered_keys missing.json; then
      fail "leaving settings.renovate_lock_wait.$key to Conary's default passed autoland-shadow check"
    fi
  done
  # And they refuse what the machine's cn would: a key Conary doesn't know,
  # a value of the wrong type, an unknown or colliding stage label, an
  # invalid settled_context, or a policy with a key it doesn't take.
  jq '.settings.bogus = 1' ${withApp.homelab} > key.json
  jq '.settings.rounds = "two"' ${withApp.homelab} > type.json
  jq '.settings.stage_labels.bogus = "waiting: bogus"' ${withApp.homelab} > stage-key.json
  jq '.settings.stage_labels.owner = .settings.hold_label' ${withApp.homelab} > stage-collide.json
  jq '.settings.settled_context = "conary/settled"' ${withApp.homelab} > settled-reserved.json
  jq '.settings.settled_context = ""' ${withApp.homelab} > settled-empty.json
  jq '. + {bogus: []}' ${policy} > policy.json
  ! ${flowFiles} flow --stand-in-keys key.json || fail "a flow config with a key Conary doesn't know was taken"
  ! ${flowFiles} flow --stand-in-keys type.json || fail "a flow config with a value of the wrong type was taken"
  ! ${flowFiles} flow --stand-in-keys stage-key.json || fail "a flow config with a stage_labels key Conary doesn't know was taken"
  ! ${flowFiles} flow --stand-in-keys stage-collide.json || fail "a flow config with colliding stage_labels was taken"
  ! ${flowFiles} flow --stand-in-keys settled-reserved.json || fail "a flow config with reserved conary/ settled_context was taken"
  ! ${flowFiles} flow --stand-in-keys settled-empty.json || fail "a flow config with empty settled_context was taken"
  ! ${flowFiles} policy policy.json || fail "a policy with a key Conary doesn't know was taken"
  touch $out
''
