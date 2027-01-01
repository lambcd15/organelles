{ config, lib, site-lib, ... }:

{
  options.site.apps.storage-limits = site-lib.mkAppOption {
    name = "Storage limits";
    homepage = "https://github.com/lambcd15/organelles";
    description = "each person's storage use and limits";
    service = "storage-limits";
    subdomain = "limits";
    port = 8610;
    # SFTPGo tells it who adds what to the shared folder, on a port Caddy does not serve
    ports.events = { port = 8611; clients = [ "sftpgo" ]; };
    auth.access.subject = [ "group:admin" ];
    extraOptions.time-zone = lib.mkOption {
      type = lib.types.str;
      default = "UTC";
      example = "Australia/Sydney";
      description = "Time zone the page tells the time in; the server itself keeps UTC";
    };
    secrets.immich-key = {
      kind = "credential";
      optional = true;
      units = [ "storage-limits" ];
      description = "Immich API key, made by an Immich admin under Account Settings, API Keys, "
        + "with the permissions adminUser.create, adminUser.read, adminUser.update, album.read and asset.read";
    };
  };
  config.site.apps = {
    lldap = {
      clients = [ "storage-limits-accounts" ];
      secrets.admin-password.units.storage-limits-accounts = config.site.apps.storage-limits.hosts;
    };
    immich.clients = [ "storage-limits" ];
    sftpgo = {
      clients = [ "storage-limits" ];
      secrets.admin-password.units = [ "storage-limits" ];
    };
  };
}
