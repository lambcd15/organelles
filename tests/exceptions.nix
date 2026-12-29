# Known exceptions to the rules, with reasons
{
  # Units that are not present on every host
  units = {
    "authelia-main.service" = "only ordered against on hosts that run it";
    "dns-pooler.service" = "not used with a tailnet";
    "firewall.service" = "nixpkgs orders after every supported firewall";
    "mysql.service" = "nixpkgs orders after every supported database";
    "s3-overflow.service" = "only present with overflow mail storage";
    "tailscaled-autoconnect.service" = "only present with a Headscale pre-auth key";
  };
  listeners-hosts = {
    "mdns: systemd-resolved runs here, but its listener does not include this host" = "the port is closed by default";
  };
  proxied-names = {
    "transmission: has a non-web public port, which a DNS proxy would block; set proxyable = false" = "peers get its address from trackers, not DNS";
  };
}
