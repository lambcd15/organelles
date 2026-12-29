{ config, lib, ... }:

# On a site within a tailnet, each name Caddy serves is a Tailscale Service, passing connections
# to Caddy as they come. Each has to be defined in the tailnet's admin console, and the host
# tagged. Names under the machine's own, photos.nas.tail1234.ts.net, would need neither, once
# Tailscale has them: https://github.com/tailscale/tailscale/issues/1196
# Services cannot be shared with other tailnets, so ./nodes.nix makes shared apps machines instead.

let
  inherit (config.site) dns domain hosts tailnet;
  names = lib.remove "@" (dns.served.${config.site.server.host} or [ ]);
  nested = lib.filter (lib.hasInfix ".") names;
in {
  config = lib.mkIf (dns.provider == "tailscale") {
    assertions = [
      { assertion = lib.length hosts == 1;
        message = "site.dns.provider is tailscale, which serves a site of one host, not ${toString hosts}: "
          + "the mesh between hosts needs DNS records; use a domain at another provider";
      }
      { assertion = config.site.mail.domains == { };
        message = "site.dns.provider is tailscale, where no mail can arrive; remove site.mail.domains, "
          + "or use a domain at another provider";
      }
      { assertion = nested == [ ];
        message = "a tailnet has no names more than one level deep, so ${toString nested} cannot be served; "
          + "give the app another subdomain";
      }
    ];
    services.tailscale = {
      permitCertUid = config.services.caddy.user;
      serve = {
        enable = true;
        services = lib.genAttrs (lib.subtractLists (lib.attrNames tailnet.nodes) names) (_: {
          endpoints = { "tcp:80" = "tcp://127.0.0.1:80"; "tcp:443" = "tcp://127.0.0.1:443"; };
        });
      };
    };
    # It fails until tailscaled has found its state, a moment after starting
    systemd.services.tailscale-serve.serviceConfig = { Restart = "on-failure"; RestartSec = 5; };
    # Apps check sign-ins at Authelia's address, and the host does not use the tailnet's DNS
    networking.hosts."127.0.0.1" = map (name: "${name}.${domain}") names;
  };
}
