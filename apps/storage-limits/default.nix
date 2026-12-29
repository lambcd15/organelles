{ config, lib, pkgs, ... }:

# One page for admins with what each person stores in Immich and SFTPGo, and has added to the
# shared folder and album, on which to change their limits.

let
  app = config.site.apps.storage-limits;
  inherit (config.site.apps) immich sftpgo;
  home-dir = "/data/home";
  shared-dir = "${home-dir}/shared";
  immich-key = app.secrets.immich-key;
in {
  site.apps.storage-limits.enabled = true;

  services.sftpgo.settings.common.actions = {
    execute_on = [ "upload" "copy" "rename" "delete" ];
    hook = "http://127.0.0.1:${toString app.ports.events.port}/";
  };

  systemd.services.storage-limits = {
    description = "Storage use and limits page";
    wantedBy = [ "multi-user.target" ];
    # listening first, it misses no uploads
    before = [ "sftpgo.service" ];
    unitConfig.RequiresMountsFor = [ shared-dir ];
    environment = {
      PORT = toString app.port;
      EVENTS_PORT = toString app.ports.events.port;
      PAGE_URL = app.url;
      HOME_DIR = home-dir;
      SHARED_DIR = shared-dir;
      SHARED_ALBUM = "Shared";
      SFTPGO_URL = "http://127.0.0.1:${toString sftpgo.port}";
      SFTPGO_PASSWORD_FILE = sftpgo.secrets.admin-password.credentials.storage-limits;
      IMMICH_URL = "http://127.0.0.1:${toString immich.port}";
      ACCENT = config.site.accent.primary;
    } // lib.optionalAttrs (builtins.pathExists immich-key.file) {
      IMMICH_KEY_FILE = immich-key.credential;
    };
    sandboxed = true;
    serviceConfig = {
      ExecStart = "${lib.getExe pkgs.python3} -I ${./storage-limits.py}";
      DynamicUser = true;
      StateDirectory = "storage-limits";
      Restart = "on-failure";
      RestartSec = 5;
      # The group SFTPGo's files are in, but of them it sees the shared folder alone
      SupplementaryGroups = [ "users" ];
      TemporaryFileSystem = "${home-dir}:ro";
      BindReadOnlyPaths = [ "-${shared-dir}" ];
    };
  };

  services.caddy.virtualHosts.${app.domain}.extraConfig = "import auth";
}
