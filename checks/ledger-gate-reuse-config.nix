# The ledger's gate-reuse lookup (burrow.ledger.gateReuse), as the module
# writes it: off, nothing of it, and the socket's conaryd as it is either
# way; on, its configuration takes whose attestations count from the ledger's
# signer workflow, and nginx passes the vhost path to it.
# tests/ledger-gate-reuse.nix runs it.
{
  self,
  pkgs,
  nixpkgs,
  cnStandIn,
  ...
}:
let
  inherit (nixpkgs) lib;
  machine =
    modules:
    (lib.nixosSystem {
      modules = [
        self.nixosModules.ledger
        ../examples/machine.nix
        {
          burrow.ledger = {
            enable = true;
            daemon = true;
            package = cnStandIn;
            anchorRepo = "sam/homelab";
            reviewers = [
              {
                login = "sams-steward[bot]";
                id = 123457;
              }
            ];
          };
        }
      ]
      ++ modules;
    }).config;
  on = {
    burrow.ledger.gateReuse = {
      enable = true;
      host = "example.org";
      repos = [ "sam/homelab" ];
      path = "/conary/gate-reuse";
    };
  };
  signer = {
    burrow.ledger.signerWorkflow = "sam/ci/.github/workflows/gate.yml";
  };

  off = machine [ ];
  hosted = machine [
    on
    signer
  ];

  unit = c: name: c.systemd.units.${name}.text;
  has = c: name: c.systemd.units ? ${name};
  checks = {
    "off, there's no lookup" =
      !(has off "conary-gate-reuse.service")
      && !(has off "conary-gate-reuse.path")
      && !(off.services.nginx.virtualHosts ? "example.org")
      && !(lib.hasInfix "conary_gate_reuse" off.services.nginx.commonHttpConfig);
    "the socket's conaryd is the same with it on" =
      unit off "conaryd.service" == unit hosted "conaryd.service";
    "on, it's a unit of its own" =
      has hosted "conary-gate-reuse.service" && has hosted "conary-gate-reuse.path";
    "its signer is the ledger's" =
      hosted.burrow.ledger.gateReuse.settings.signer == "sam/ci/.github/workflows/gate.yml"
      && hosted.burrow.ledger.gateReuse.settings.signer == hosted.burrow.ledger.signerWorkflow;
    "without fresh runners, GitHub's hosted runners alone" =
      hosted.burrow.ledger.gateReuse.settings.fresh == null;
    "nginx passes the vhost path to it" =
      hosted.services.nginx.virtualHosts."example.org".locations."/conary/gate-reuse".proxyPass
      == "http://127.0.0.1:8091"
      && hosted.burrow.ledger.gateReuse.url == "https://example.org/conary/gate-reuse";
    "nginx caps gate-reuse body size and rate-limits by client IP" =
      lib.hasInfix "limit_req_zone $binary_remote_addr zone=conary_gate_reuse:10m rate=10r/s;" hosted.services.nginx.commonHttpConfig
      &&
        lib.hasInfix "client_max_body_size 64k;"
          hosted.services.nginx.virtualHosts."example.org".locations."/conary/gate-reuse".extraConfig
      &&
        lib.hasInfix "limit_req zone=conary_gate_reuse burst=20 nodelay;"
          hosted.services.nginx.virtualHosts."example.org".locations."/conary/gate-reuse".extraConfig;
    "gate-reuse gets its own 0700 index dir and ReadWritePaths under ProtectSystem=strict" =
      let
        d = hosted.systemd.tmpfiles.settings.burrow."/var/cache/conary/gate-reuse".d;
      in
      hosted.systemd.services.conary-gate-reuse.environment.CONARY_INDEX_DIR
      == "/var/cache/conary/gate-reuse"
      && lib.elem "/var/cache/conary/gate-reuse" hosted.systemd.services.conary-gate-reuse.serviceConfig.ReadWritePaths
      && d.mode == "0700"
      && d.user == hosted.burrow.user
      && d.group == hosted.users.users.${hosted.burrow.user}.group
      && !(off.systemd.tmpfiles.settings.burrow ? "/var/cache/conary/gate-reuse");
    "conaryd uses its DynamicUser CacheDirectory real path and global env stays clean" =
      hosted.systemd.services.conaryd.serviceConfig.CacheDirectory == "conaryd"
      && hosted.systemd.services.conaryd.serviceConfig.CacheDirectoryMode == "0700"
      && hosted.systemd.services.conaryd.environment.CONARY_INDEX_DIR == "/var/cache/private/conaryd"
      && !(hosted.environment.variables ? CONARY_CACHE_DIR)
      && !(hosted.environment.variables ? CONARY_INDEX_DIR);
  };
  failed = lib.attrNames (lib.filterAttrs (_: ok: !ok) checks);
in
if failed != [ ] then
  throw "ledger-gate-reuse-config: ${lib.concatStringsSep "; " failed}"
else
  pkgs.writeText "ledger-gate-reuse-config" (lib.concatStringsSep "\n" (lib.attrNames checks) + "\n")
