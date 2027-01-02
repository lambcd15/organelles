{ config, lib, site-lib, ... }:

{
  options.site.apps.home-assistant = site-lib.mkAppOption {
    health.path = "/manifest.json";
    name = "Home Assistant";
    homepage = "https://www.home-assistant.io";
    description = "home automation";
    simpleicon = "homeassistant";
    subdomain = "homeassistant";
    port = 8123;
    stateSubdirs = [ "state" ".storage" "blueprints" ];
    secrets = {
      secrets = { kind = "credential"; description = "Home Assistant secrets.yaml"; owner = "hass"; };
      radar = {
        kind = "credential";
        optional = true;
        units = [ "bom-radar" ];
        description = "The rain radar nearest the house, as the number of its images on bom.gov.au, such as IDR713";
      };
    };
  };
}
