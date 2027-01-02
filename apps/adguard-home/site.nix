{ config, lib, site-lib, ... }:

{
  options.site.apps.adguard-home = site-lib.mkAppOption {
    # it has no users of its own, so its address is behind Authelia
    health = { path = "/control/status"; body = ''"running":true''; };
    name = "AdGuard Home";
    homepage = "https://adguard.com/adguard-home/overview.html";
    description = "ad blocking for the home network";
    simpleicon = "adguard";
    service = "adguardhome";
    subdomain = "adblock";
    port = 8053;
    # a DNS provider's proxy passes web traffic alone
    proxyable = false;
    ports.dns = site-lib.public 53 "adguardhome" // { protocols = [ "tcp" "udp" ]; };
    auth.access.subject = [ "group:admin" ];
    extraOptions.lan-address = lib.mkOption {
      type = lib.types.str;
      example = "192.168.0.10";
      description = ''
        The address it answers the network's devices on, which has to stay the
        same. Not every address, as the host's own resolvers have port 53 on
        some, and the internet must never reach it.
      '';
    };
  };
  # Home Assistant shows its numbers and switches
  config.site.apps.adguard-home.clients = lib.mkIf config.site.apps.home-assistant.enabled {
    home-assistant = config.site.apps.home-assistant.hosts;
  };
}
