{ config, lib, site-lib, ... }:

{
  options.site.apps.mealie = site-lib.mkAppOption {
    health.path = "/api/app/about";
    name = "Mealie";
    homepage = "https://docs.mealie.io";
    description = "recipe manager";
    subdomain = "mealie";
    port = 9925;
    branding = {
      "/favicon.ico" = "mealie/favicon.ico";
      "/icons/*" = "mealie/";
    };
    auth.policy.admins = "one_factor";
    auth.clients.mealie = {
      redirects = [ "login" "http://localhost:${toString config.site.apps.mealie.port}/login" ];
      secret.units = [ "mealie" ];
    };
    secrets = {
      credentials-env = { kind = "credential"; description = "Mealie SMTP environment"; };
    };
  };
  config.site.apps.llm.secrets.api-key.units.mealie =
    lib.mkIf config.site.apps.llm.enabled config.site.apps.mealie.hosts;
}
