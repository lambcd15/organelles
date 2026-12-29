# Invalid sites, and the error each must give
{ lib, sites }:

let
  inherit (sites) lone site hosted;
  toplevel = site: site.nixosConfigurations.alpha.config.system.build.toplevel;
  several = hosts: settings: site {
    hosts = by-name: { common = [ by-name.hardware-vm ]; hosts = lib.mapAttrs (_: names: { modules = map (name: by-name.${name}) names; }) hosts; };
    site = { domain = "example.org"; dns.provider = "cloudflare"; } // settings;
  };
in lib.mapAttrs (_: { site, message }: { system = toplevel site; inherit message; }) {
  authelia-without-lldap = {
    site = lone (by-name: [ by-name.authelia ]) { };
    message = "authelia: LLDAP is required, but no host runs it";
  };
  syncthing-without-lldap = {
    site = lone (by-name: [ by-name.syncthing ]) { };
    message = "syncthing: sign-in requires LLDAP, but no host runs it";
  };
  several-hosts-without-databases = {
    site = several { alpha = [ "vaultwarden" ]; beta = [ ]; } { };
    message = "site.databases.host is not set";
  };
  one-host-replicated = {
    site = several { alpha = [ ]; beta = [ ]; } { ha.preference = [ "alpha" ]; };
    message = "site.ha.preference names only alpha";
  };
  replicated-at-cloudflare = {
    site = several { alpha = [ ]; beta = [ ]; } { ha.preference = [ "alpha" "beta" ]; };
    message = "only the bunny provider supports them";
  };
  lldap-away-from-the-databases = {
    site = several { alpha = [ ]; beta = [ "lldap" ]; } { databases.host = "alpha"; };
    message = "LLDAP runs beside the primary, so must be on every host in site.databases.hosts";
  };
  tailnet-of-two = {
    site = several { alpha = [ ]; beta = [ ]; } { databases.host = "alpha"; domain = "tail1234.ts.net"; dns.provider = "tailscale"; };
    message = "which serves a site of one host";
  };
  tailnet-with-mail = {
    site = lone (by-name: with by-name; [ authelia lldap mail ]) (hosted // { domain = "tail1234.ts.net"; dns.provider = "tailscale"; });
    message = "does not support adding DNS records, as hosted mail requires";
  };
  sharing-an-app-not-run = {
    site = lone (_: [ ]) { domain = "tail1234.ts.net"; dns.provider = "tailscale"; tailnet.shared-apps = [ "memos" ]; };
    message = "site.tailnet.shared-apps names memos, which no host runs";
  };
  sharing-without-a-tailnet = {
    site = lone (by-name: [ by-name.memos ]) { tailnet.shared-apps = [ "memos" ]; };
    message = "but site.dns.provider is cloudflare";
  };
  mail-without-settings = {
    site = lone (by-name: with by-name; [ authelia lldap mail ]) { };
    message = "add site.mail.domains.\"example.org\"";
  };
  mail-without-storage = {
    site = lone (by-name: with by-name; [ authelia lldap mail ]) { mail = removeAttrs hosted.mail [ "storage" ]; };
    message = "site.mail.storage.primary is empty";
  };
  mail-without-sign-in = {
    site = lone (by-name: [ by-name.mail ]) hosted;
    message = "not Authelia, which Stalwart signs in through";
  };
  one-subdomain-twice = {
    site = lone (by-name: with by-name; [ memos vikunja ]) { apps = { memos.subdomain = "notes"; vikunja.subdomain = "notes"; }; };
    message = "subdomain notes claimed by memos, vikunja";
  };
  one-port-twice = {
    site = lone (by-name: with by-name; [ memos vikunja ]) { apps = { memos.port = 5000; vikunja.port = 5000; }; };
    message = "port 5000 claimed by memos, vikunja";
  };
  full-name-in-dns = {
    site = lone (_: [ ]) { dns = { provider = "cloudflare"; records = [ { name = "www.example.org"; type = "CNAME"; value = "example.org."; } ]; }; };
    message = "www.example.org should be relative to example.org";
  };
  data-mounts-without-data = {
    site = lone (by-name: [ by-name.data-mounts ]) { };
    message = "which this host does not mount";
  };
  secret-not-made = {
    site = lone (_: [ { site.secrets.unmade.kind = "credential"; } ]) { };
    message = "alpha needs secrets that do not exist: secrets/credentials/unmade.age; create them with `nix run .#secrets`";
  };
} // {
  no-hardware-module = {
    system = (site {
      hosts = _: { common = [ ]; hosts.alpha.modules = [ ]; };
      site = { domain = "example.org"; dns.provider = "cloudflare"; };
    }).minimalConfigurations.alpha.config.system.build.toplevel;
    message = "gives alpha no hardware- module";
  };
}
