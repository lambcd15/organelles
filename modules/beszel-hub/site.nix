{ config, lib, site-lib, ... }:

{
  options.site.apps.beszel = site-lib.mkAppOption {
    health.path = "/api/health";
    name = "Beszel";
    homepage = "https://beszel.dev";
    description = "System monitoring";
    service = "beszel-hub";
    subdomain = "systems";
    port = 8090;
    branding."/static/icon.svg" = "beszel-hub/icon.svg";
    ports.agent = { port = 45876; unit = "beszel-agent"; hosts = config.site.hosts; };
    admin = null;
    extra-groups = [ "admin" ];
    extraOptions = {
      publicKey = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = ''
          Public key of the Beszel hub, shown when adding a system.
          The agents don't run until it is set.
        '';
      };
      extra-filesystems = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Additional filesystems the agent should monitor";
      };
    };
    auth = {
      policy = { };
      clients.beszel = {
        redirects = [ "api/oauth2-redirect" ];
        # entered in its web UI
        secret.hosts = [ ];
      };
    };
    secrets = {
      # beszel-agent loads it wherever it runs
      token = { kind = "credential"; description = "Beszel hub token"; hosts = [ ]; };
    };
  };
}
