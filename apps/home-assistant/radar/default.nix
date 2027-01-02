{ config, lib, pkgs, ... }:

# The Bureau of Meteorology's rain radar as a moving picture, for a camera in Home Assistant and
# the Telegram bot, from the files it publishes for personal use. Which radar is a secret, as it
# tells where the house is.

let
  radar = config.site.apps.home-assistant.secrets.radar;
  dir = "/var/lib/bom-radar";
in lib.mkIf (builtins.pathExists radar.file) {
  # Home Assistant won't start if a directory it is told of is missing
  systemd.tmpfiles.rules = [ "d ${dir} 0750 hass hass -" ];

  systemd.services.bom-radar = {
    description = "Fetch the rain radar";
    wants = [ "network-online.target" ];
    after = [ "network-online.target" ];
    startAt = "*:0/5";
    environment = {
      RADAR_FILE = radar.credential;
      RADAR_DIR = dir;
    };
    sandboxed = true;
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${pkgs.python3.withPackages (python: [ python.pillow ])}/bin/python -I ${./radar.py}";
      User = "hass";
      Group = "hass";
      StateDirectory = "bom-radar";
      StateDirectoryMode = "0750";
      TimeoutStartSec = "4min";
      # its warnings, but not a start and a finish every five minutes
      SyslogLevel = "notice";
      LogLevelMax = "notice";
    };
  };

  services.home-assistant = {
    extraComponents = [ "local_file" ];
    # What the Telegram bot may send
    config.homeassistant.allowlist_external_dirs = [ dir ];
  };
}
