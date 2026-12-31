{ config, lib, pkgs, notify, ... }:

# Drive self-tests, wear and reports. smartd runs the tests and raises a fault within half an
# hour; drive-health reads every drive daily into /run/drive-health/status.json, which anything
# may read, and keeps what it needs to see a drive change. drive-heat reads their temperatures every
# ten minutes. Needs the notify module.

let
  smartmontools = pkgs.smartmontools;
  program = "${lib.getExe pkgs.python3} -I ${./drive_health.py}";
  # `sudo drive-health` shows the report's table, and `sudo drive-health alerts` the past heat alerts
  show = pkgs.writeShellScriptBin "drive-health" ''
    PATH=${lib.makeBinPath [ smartmontools ]} exec ${program} "''${1:-show}"
  '';
  alert = pkgs.writeShellScript "smartd-alert" ''
    printf '%s\n' "$SMARTD_MESSAGE" | ${lib.getExe notify} --urgent "${config.site.server.host}: $SMARTD_FAILTYPE on $SMARTD_DEVICE"
  '';
  # T/MM/DD/weekday/HH, in UTC. A long test of a 14 TB drive takes about a day, so each drive starts
  # 48 hours after the one before, from the 10th: clear of a scrub at the start of the month.
  schedule = "(S/../../3/14|L/../10/./14:048)";
  service = {
    path = [ smartmontools notify ];
    sandboxed = true;
    serviceConfig = {
      Type = "oneshot";
      StateDirectory = "drive-health";
      StateDirectoryMode = "0700";
      RuntimeDirectory = "drive-health";
      RuntimeDirectoryMode = "0755";
      RuntimeDirectoryPreserve = true;
      ReadWritePaths = [ "/var/spool/notify" ];
      # SMART is read with raw commands to the drive
      PrivateDevices = false;
      CapabilityBoundingSet = [ "CAP_SYS_RAWIO" "CAP_SYS_ADMIN" ];
      # smartctl's NVMe and ATA requests
      SystemCallFilter = [ "@system-service" ];
    };
  };
in {
  environment.systemPackages = [ show smartmontools ];

  services.smartd = {
    enable = true;
    # every drive present when it starts; -a watches all it can; -W is the one heat limit that suits both kinds
    defaults.autodetected = "-a -s ${schedule} -W 0,0,70 -m <nomailer> -M exec ${alert}";
    notifications = { mail.enable = false; wall.enable = false; x11.enable = false; };
    # remembers a drive's counts, and catches up a test missed while off
    extraOptions = [ "--savestates=/var/lib/smartd/" ];
  };
  systemd.services.smartd.serviceConfig.StateDirectory = "smartd";

  systemd.services.drive-health = lib.recursiveUpdate service {
    description = "Read every drive's health";
    serviceConfig.ExecStart = "${program} check";
  };
  systemd.timers.drive-health = {
    wantedBy = [ "timers.target" ];
    timerConfig = { OnBootSec = "5min"; OnUnitActiveSec = "1d"; };
  };

  systemd.services.drive-heat = lib.recursiveUpdate service {
    description = "Alert on a drive that is too hot";
    serviceConfig.ExecStart = "${program} heat";
    environment = lib.optionalAttrs (config.site.drive-health.fan-state != null) { FAN_STATE = config.site.drive-health.fan-state; };
  };
  systemd.timers.drive-heat = {
    wantedBy = [ "timers.target" ];
    timerConfig = { OnBootSec = "10min"; OnUnitActiveSec = "10min"; };
  };

  systemd.services.drive-report = lib.recursiveUpdate service {
    description = "Send the drive report";
    serviceConfig.ExecStart = "${program} report";
  };
  systemd.timers.drive-report = {
    wantedBy = [ "timers.target" ];
    timerConfig = { OnCalendar = config.site.drive-health.report-at; Persistent = true; };
  };
}
