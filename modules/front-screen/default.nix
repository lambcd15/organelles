{ config, lib, pkgs, ... }:

# The AOOSTAR WTR MAX's front screen: a loop of pages, each drawn here and sent
# as a picture. The screen is a USB serial device whose protocol asterctl's
# author worked out from the vendor's software; nothing here is Aoostar's.

let
  device = "/dev/serial/by-id/usb-Synwit_USB_Virtual_COM-if00";
  # Pictures shown whole on the first page. They live on the data drives, not
  # in the repository, which is public.
  pictures = "/data/front-screen";
  # Drive wear, which only root may read; without the file the page leaves it out
  health = "/run/drive-health/status.json";
  asterctl = pkgs.callPackage ./asterctl.nix { };
  lcd-cards = pkgs.callPackage ./lcd-cards.nix { };
  inherit (config.site.front-screen) lit brightness;
  # asterctl, kept from leaving one still picture on the panel
  careful-asterctl = pkgs.writeShellScript "careful-asterctl" ''
    exec ${pkgs.python3.withPackages (python: [ python.pillow ])}/bin/python3 ${./screen.py} \
      ${lib.getExe asterctl} ${lit.from} ${lit.until} ${toString brightness} "$@"
  '';
  apps = lib.mapAttrsToList (_: app: {
    name = lib.toSentenceCase app.subdomain;
    url = "http://localhost:${toString app.port}${app.health.path}";
    inherit (app.health) status;
  }) (lib.filterAttrs (_: app: app.enabled && app.host == config.site.server.host
    && app.health != null && app.health.path != null) config.site.apps);
  page = name: options: { type = "plugin"; id = lib.toLower name; plugin = "${./pages.py}:${name}"; } // options;
  settings = (pkgs.formats.yaml { }).generate "front-screen.yaml" {
    display = {
      inherit device;
      asterctl = "${careful-asterctl}";
      # longer than any page stays up, so each is sent once per turn
      frame_interval = 60;
    };
    collector.history_file = null;
    rotation.default_duration = 8;
    cards = [
      { type = "image"; id = "picture"; path = pictures; mode = "contain"; per_visit = "one"; }
      (page "Overview" { inherit apps; })
      (page "Storage" { volumes = { Data = "/data"; System = "/"; }; })
      (page "Drives" { mount = "/data"; inherit health; })
      (page "Apps" { inherit apps; })
    ];
  };
in {
  # drive temperatures, readable without root
  boot.kernelModules = [ "drivetemp" ];

  # it asks each app whether it is well, as the status page does
  site.reach.probes = [ "front-screen" ];

  systemd.tmpfiles.rules = [ "d ${pictures} 0755 admin users -" ];

  systemd.services.front-screen = {
    description = "Pages on the front screen";
    wantedBy = [ "multi-user.target" ];
    after = [ "network.target" ];
    unitConfig.RequiresMountsFor = pictures;
    environment = {
      TZ = config.site.front-screen.time-zone;
      TZDIR = "${pkgs.tzdata}/share/zoneinfo";
    };
    sandboxed = true;
    serviceConfig = {
      ExecStart = "${lib.getExe lcd-cards} run --config ${settings}";
      # a stopped service must not leave its last page showing
      ExecStopPost = "-${lib.getExe asterctl} --device ${device} --off";
      Restart = "always";
      RestartSec = 30;
      DynamicUser = true;
      SupplementaryGroups = [ "dialout" ];
      PrivateDevices = false;
      DevicePolicy = "closed";
      DeviceAllow = [ "char-ttyACM rw" ];
      IPAddressDeny = "any";
      IPAddressAllow = "localhost";
      # a stuck page must never cost the apps anything
      MemoryMax = "256M";
      CPUWeight = 20;
    };
  };
}
