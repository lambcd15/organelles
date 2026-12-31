{ config, lib, pkgs, ... }:

# Case fans that follow the hottest hard drive. The firmware turns them by the board's own sensors
# alone, and gets them back whenever this stops, fails or can't read a temperature.

let
  cfg = config.site.fan-control;
  settings = (pkgs.formats.json { }).generate "fan-control.json" {
    inherit (cfg) fans chip board processor;
    readings = "/run/machine-metrics/fans.prom";
  };
  program = "${lib.getExe pkgs.python3} -I ${./fan_control.py} ${settings}";
in {
  # The kernel's own it87 doesn't know the chip
  boot.extraModulePackages = [ config.boot.kernelPackages.it87 ];
  boot.kernelModules = [ "it87" "drivetemp" ];

  environment.systemPackages = [ (pkgs.writeShellScriptBin "fan-control" "exec ${program} show") ];

  site.drive-health.fan-state = "${program} json";

  systemd.services.fan-control = {
    description = "Turn the fans by the drives' temperature";
    wantedBy = [ "multi-user.target" ];
    after = [ "systemd-modules-load.service" ];
    startLimitIntervalSec = 0;
    sandboxed = true;
    serviceConfig = {
      Type = "notify";
      ExecStart = "${program} run";
      # also after a crash, or a hang the watchdog ends
      ExecStopPost = "${program} release";
      WatchdogSec = "1min";
      Restart = "always";
      RestartSec = "30s";
      # the fans are set through /sys
      ProtectKernelTunables = false;
      # shared with machine-metrics, whose files must stay
      RuntimeDirectory = "machine-metrics";
      RuntimeDirectoryMode = "0755";
      RuntimeDirectoryPreserve = true;
    };
  };
}
