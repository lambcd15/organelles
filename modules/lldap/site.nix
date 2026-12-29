{ config, lib, site-lib, ... }:

{
  options.site.apps.lldap = site-lib.mkAppOption {
    health.path = "/health";
    name = "LLDAP";
    homepage = "https://github.com/lldap/lldap";
    description = "user account management";
    followsPrimary = true;
    subdomain = "users";
    port = 17170;
    clients = [ "lldap-groups" ];
    ports.ldap = { port = 3890; exposure = "mesh"; };
    extraOptions = {
      base-dn = lib.mkOption {
        type = lib.types.str;
        readOnly = true;
        default = lib.concatMapStringsSep "," (dc: "dc=" + dc) (lib.splitString "." config.site.domain);
        defaultText = lib.literalMD "from the site's domain";
        description = "LLDAP's base DN, for clients on any host";
      };
      admin-user = lib.mkOption {
        type = lib.types.str;
        readOnly = true;
        default = "admin";
        description = "LLDAP's administrator, which clients bind as";
      };
      standalone-groups = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Groups LLDAP holds beyond those the enabled apps' auth and guides and the mail domains check";
      };
      prune-groups = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Whether LLDAP's groups that the site does not name are deleted,
          and with them their memberships. LLDAP's own lldap_* groups are always kept.
        '';
      };
    };
    secrets = {
      jwt = { kind = "key"; generate = "rand"; units = [ "lldap" ]; };
      key-seed = { kind = "key"; generate = "rand"; units = [ "lldap" ]; };
      admin-password = {
        kind = "password";
        description = "LLDAP admin login, used at its web UI";
        units = with config.site.apps.lldap; { lldap = hosts; lldap-groups = hosts; };
      };
    };
  };
  # beside the primary: a search is eight queries, but one LDAP request
  config.site.databases.postgres.lldap.units.lldap = config.site.apps.lldap.hosts;
}
