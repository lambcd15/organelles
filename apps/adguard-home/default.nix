{ config, lib, ... }:

# Answers the home network's name lookups, and refuses those for advertising. The router tells
# devices to ask here; this host itself doesn't, so that it still finds names with this stopped.

let
  app = config.site.apps.adguard-home;
  list = id: name: {
    inherit id name;
    enabled = true;
    url = "https://adguardteam.github.io/HostlistsRegistry/assets/filter_${toString id}.txt";
  };
in {
  site.apps.adguard-home.enabled = true;

  services.adguardhome = {
    enable = true;
    # Names allowed or blocked on its page, and Home Assistant's switches, are kept; what is set
    # here is put back at each start.
    mutableSettings = true;
    settings = {
      http.address = "127.0.0.1:${toString app.port}";
      dns = {
        bind_hosts = [ app.lan-address ];
        port = app.ports.dns.port;
        # Encrypted, and refusing known malware, as for the host itself
        upstream_dns = [ "tls://security.cloudflare-dns.com" "tls://dns.quad9.net" ];
        upstream_mode = "parallel";
        bootstrap_dns = [ "1.1.1.2" "9.9.9.9" ];
        enable_dnssec = true;
        cache_optimistic = true;
        # Otherwise one busy device is refused
        ratelimit = 0;
      };
      filters = [ (list 1 "AdGuard DNS filter") (list 2 "AdAway default blocklist") ];
      # Who looked up what
      querylog.interval = "168h";
    };
  };

  systemd.services.adguardhome = {
    # The address has to be there to listen on
    wants = [ "network-online.target" ];
    after = [ "network-online.target" ];
    unitConfig.StartLimitIntervalSec = lib.mkForce 0;
  };

  services.caddy.virtualHosts.${app.domain}.extraConfig = "import auth";
}
