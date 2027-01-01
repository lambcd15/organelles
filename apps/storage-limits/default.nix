{ config, lib, pkgs, site-lib, ... }:

# One page for admins with what each person stores in Immich and SFTPGo, and has added to the
# shared folder and album, on which to change their limits. It gives everyone in LLDAP who may use
# an app their account there; whoever leaves LLDAP keeps their files.

let
  app = config.site.apps.storage-limits;
  inherit (config.site.apps) immich lldap sftpgo;
  accounts-unit = "storage-limits-accounts";
  accounts-user = "storage-accounts";
  accounts-file = "/run/${accounts-unit}/accounts.json";
  GiB = 1024 * 1024 * 1024;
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
      PHOTOS_DIR = "${config.services.immich.mediaLocation}/library";
      USERS_URL = lldap.url;
      ACCOUNTS_FILE = accounts-file;
      APP_GROUPS = builtins.toJSON { photos = site-lib.groups-of immich; files = site-lib.groups-of sftpgo; };
      ADMIN_GROUP = "admin";
      # What a new person starts with
      PHOTOS_LIMIT = toString (config.services.immich.settings.oauth.defaultStorageQuota * GiB);
      FILES_LIMIT = toString (1024 * GiB);
      SHARED_LIMIT = toString (10 * 1024 * GiB);
      ACCENT = config.site.accent.primary;
      TZ = app.time-zone;
      TZDIR = "${pkgs.tzdata}/share/zoneinfo";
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
      SupplementaryGroups = [ "users" accounts-user ];
      TemporaryFileSystem = "${home-dir}:ro";
      BindReadOnlyPaths = [ "-${shared-dir}" ];
    };
  };

  # Apart from the page, so that it never holds LLDAP's admin password
  systemd.services.${accounts-unit} = {
    description = "List LLDAP's people for the storage limits page";
    after = [ "lldap.service" ];
    wants = [ "lldap.service" ];
    startAt = "minutely";
    path = [ pkgs.curl pkgs.jq ];
    environment = {
      LLDAP_URL = "http://localhost:${toString lldap.port}";
      ADMIN_USER = lldap.admin-user;
      ACCOUNTS_FILE = accounts-file;
    };
    script = builtins.readFile ./accounts.sh;
    sandboxed = true;
    serviceConfig = {
      Type = "oneshot";
      # a dynamic user's directory in /run is closed to others
      User = accounts-user;
      Group = accounts-user;
      RuntimeDirectory = accounts-unit;
      RuntimeDirectoryMode = "0750";
      RuntimeDirectoryPreserve = true;
      UMask = "0027";
      # its errors, but not a start and a finish every minute
      SyslogLevel = "notice";
      LogLevelMax = "notice";
    };
  };
  users.users.${accounts-user} = { isSystemUser = true; group = accounts-user; };
  users.groups.${accounts-user} = { };

  services.caddy.virtualHosts.${app.domain}.extraConfig = "import auth";
}
