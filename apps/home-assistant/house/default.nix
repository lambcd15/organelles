# The automations, helpers and dashboards for this house. They add to whatever is made in Home
# Assistant's own pages, and can't be changed there.
{ lib, pkgs, ... }:

let
  entities = import ./entities.nix;
  dashboards = import ./dashboards.nix entities;
in {
  services.home-assistant = {
    # Each still has to be added once in the browser, where it is signed in or paired.
    extraComponents = [
      "adguard"
      "advantage_air"
      "goodwe"
      "openweathermap"
      "speedtestdotnet"
      "telegram_bot"
      "tuya"
      "upnp"
      "zha"
    ];
    config = {
      homeassistant.packages.house = import ./automations.nix entities // import ./helpers.nix entities;
      recorder.purge_keep_days = 3650;
      lovelace.dashboards = lib.mapAttrs (path: { title, icon, views }: {
        mode = "yaml";
        # Generated as JSON, which is also YAML
        filename = "${pkgs.writeText "${path}.yaml" (builtins.toJSON { inherit title views; })}";
        inherit title icon;
        show_in_sidebar = true;
      }) dashboards;
    };
  };
}
