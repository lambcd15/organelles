{ lib, pkgs, notify, ... }:

# Copies USB drives into the shared folder with `sudo import-drive`, never writing to the drive.
# The import is a service, so it outlives the terminal. Needs the notify module.
#
# sendoff keeps one copy of each distinct file in the store, and links to it from a tree per drive.
# SFTPGo leaves links out of zips and gives the wrong size for them over WebDAV, so the shared folder
# gets ordinary files instead, reflinked so that they take no more space.
#
# With --once, a file that the shared folder has already is left out and listed in a note there.

let
  store = "/data/imports";
  shared = "/data/home/shared";
  # sendoff's copy of its catalogue, kept with the store so that the two are only ever deleted together
  cache = "${store}/.cache";
  # What --once knows of the shared folder. Apart from the store, which can be deleted.
  index = "/data/imports-index";
  request = "/run/drive-import/request";
  sendoff = pkgs.callPackage ./package.nix { };
  once = pkgs.writers.writePython3Bin "import-once" {
    libraries = [ pkgs.python3Packages.blake3 ];
    flakeIgnore = [ "E501" ];
  } ./once.py;
  tool = name: file: pkgs.writeShellApplication {
    inherit name;
    runtimeInputs = [ notify sendoff once pkgs.coreutils pkgs.findutils pkgs.gawk pkgs.gnugrep pkgs.systemd pkgs.util-linux ];
    runtimeEnv = { STORE = store; SHARED = shared; INDEX = index; REQUEST = request; XDG_CACHE_HOME = cache; };
    text = builtins.readFile file;
  };
in {
  environment.systemPackages = [ (tool "import-drive" ./import-drive.sh) ];

  # Drives from Windows and cameras
  boot.supportedFilesystems = { ntfs = true; exfat = true; };

  systemd.services.drive-import = {
    description = "Copy a USB drive into the shared folder";
    unitConfig.RequiresMountsFor = [ store shared ];
    path = [ "/run/wrappers" "/run/current-system/sw" ]; # mount's helpers
    environment.XDG_CACHE_HOME = cache;
    serviceConfig = {
      Type = "exec";
      ExecStart = lib.getExe (tool "drive-import" ./drive-import.sh);
      # The drive is mounted for this service alone, and let go however it ends
      PrivateMounts = true;
      UMask = "0007";
      Nice = 10;
      IOSchedulingClass = "best-effort";
      IOSchedulingPriority = 7;
      # sendoff finishes the files in hand on an interrupt
      KillSignal = "SIGINT";
      TimeoutStopSec = "5min";
    };
  };
}
