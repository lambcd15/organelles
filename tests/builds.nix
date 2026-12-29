# Builds that evaluation cannot check, except those already covered by the stories
{ lib, pkgs, sites }:

let
  alpha = site: site.nixosConfigurations.alpha.config;
  configurations = name: site: pkgs.runCommand "configurations-${name}" { } (lib.concatStrings (lib.mapAttrsToList (host: system: let
    inherit (system) config;
    unit = service: config.systemd.units."${service}.service".unit;
  in ''
    echo ${host}: ${toString (config.system.checks ++ map unit [ "gatus-aggregator-report" "nftables" ])} \
      ${config.environment.etc."dns-pooler/config.toml".source or ""} >> $out
    ${lib.getExe config.services.caddy.package} adapt --adapter caddyfile --config ${config.services.caddy.configFile} > /dev/null
  '') site.nixosConfigurations));
  home = site: pkgs.runCommand "home" { caddyfile = (alpha site).services.caddy.virtualHosts."example.org".extraConfig; } ''
    cd $(grep -o '/nix/store/[^ ]*-static-root' <<< "$caddyfile")
    for page in index.txt index-public.html index-private.html services.html; do
      [ -s $page ] || { echo "FAILED: $page is empty"; exit 1; }
      ! grep -nE '\$[A-Z]' $page || { echo "FAILED: $page has variables left in it"; exit 1; }
    done
    touch $out
  '';
in {
  empty = (alpha (sites.lone (_: [ ]) { })).system.build.toplevel;
  caddy-tailscale = (alpha sites.shapes.lone-tailnet).services.caddy.package;
  installer = pkgs.writeText "installer" (lib.concatMapStringsSep "\n" (name: sites.shapes.lone-tailnet.apps.x86_64-linux.${name}.program)
    [ "install" "installer-image" ]);
  home = home (sites.lone (by-name: [ by-name.site-root ]) { });
  home-own = home (sites.lone (by-name: map (name: by-name.${name}) (sites.apps ++ [ "lldap" "site-root" ]))
    (sites.needed.mail // { inherit (import ../conf/site.nix) home logo accent; }));
} // lib.mapAttrs' (name: site: lib.nameValuePair "configurations-${name}" (configurations name site)) sites.shapes
