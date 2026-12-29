# A deliberate fault for each rule, and the problem the rule must report
{ lib, sites }:

let
  break = modules: module: problem: {
    inherit problem;
    config = (sites.lone (by-name: map (name: by-name.${name}) ([ "authelia" "lldap" ] ++ modules) ++ [ module ]) { }).nixosConfigurations.alpha.config;
  };
  service = settings: { systemd.services.broken = { script = "true"; } // settings; };
in {
  listeners-hosts = break [ ] { site.ports.valkey.hosts = lib.mkForce [ ]; }
    "valkey: redis-shared runs here, but its listener does not include this host";
  listeners-resolved = break [ ] { systemd.services.mail-relay.script = "true"; }
    "mail-submission-local: mail-relay listens on 10587 outside confinement";
  clients-reach = break [ "memos" ] { site.apps.memos = { clients.other = [ "beta" ]; exposure = "local"; }; }
    "memos: has clients on beta, but is only accessible on alpha";
  sandbox-paths = break [ ] (service { serviceConfig.ReadWritePaths = [ "/data/unmade" ]; })
    "broken: needs /data/unmade, which nothing creates";
  mesh-order = break [ ] ({ config, ... }: { systemd.services.broken.script = "listen ${config.site.mesh.addresses.alpha}"; })
    "broken: uses the mesh address, but is not ordered after wg0-online";
  units-exist = break [ ] (service { after = [ "unmade.target" ]; })
    "broken: refers to unmade.target, which does not exist";
  paths-restart = break [ ] { systemd = (service { }).systemd // { paths.broken.pathConfig.PathExists = "/etc/broken"; }; }
    "broken: is started by a path unit, so the old version may keep running after a switch; set stopIfChanged = false";
  signed-in = break [ "transmission" ] ({ config, ... }: { services.caddy.virtualHosts.${config.site.apps.transmission.domain}.extraConfig = lib.mkForce ""; })
    "transmission: restricts access, but its virtual host does not import auth";
  groups-made = break [ "storyteller" "memos" ] { systemd.services.lldap-groups.environment.DECLARED_GROUPS = lib.mkForce "[]"; }
    "memos: group memos is not declared in LLDAP";
  health-units = break [ "memos" ] { site.apps.memos.service = lib.mkForce null; }
    "memos: has a health check, but no unit on this host";
  state-kept = break [ "memos" ] { virtualisation.fileSystems."/data" = { device = "none"; fsType = "tmpfs"; }; }
    "memos: /var/lib/memos is not on /data";
  public-ports = break [ ] { site.ports.broken = { port = 1234; unit = "sshd"; hosts = [ "alpha" ]; exposure = "public"; }; }
    "tcp 1234 is public, but not listed in tests/public.nix";
  proxied-names = break [ "sftpgo" ] { site.apps.sftpgo.proxyable = true; }
    "sftpgo: has a non-web public port, which a DNS proxy would block; set proxyable = false";
  world-writable = break [ ] { systemd.tmpfiles.rules = [ "d /var/lib/broken 0777 root root -" ]; }
    "tmpfiles: /var/lib/broken is world-writable";
  challenges-ignored = break [ ] { site.dns.ignore = lib.mkForce [ "www" ]; }
    "site.dns.ignore lacks _acme-challenge, so dns-pooler may delete a certificate's challenge";
  warnings = break [ ] { warnings = [ "sign-in is now off by default" ]; }
    "sign-in is now off by default";
}
