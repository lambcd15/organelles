{ config, lib, pkgs, utils, ... }:

let
  app = config.site.apps.sftpgo;
  sftpgo-user = "sftpgo";
  sftpgo-pkg = pkgs.callPackage ./package.nix { };
  sftpgo-admin-user = "admin";
  webdav-prefix = "/dav";
  admin-password = app.secrets.admin-password.credential;
  sftpgo-exec = pkgs.writeShellScript "sftpgo-start" ''
    export SFTPGO_DEFAULT_ADMIN_USERNAME="${sftpgo-admin-user}"
    export SFTPGO_DEFAULT_ADMIN_PASSWORD="$(< ${admin-password})"
    exec ${sftpgo-pkg}/bin/sftpgo serve ${utils.escapeSystemdExecArgs config.services.sftpgo.extraArgs}
  '';
  # The username and display name of whoever is signing in
  username = "{{.Name}}";
  display-name = "{{.IDPFieldname}}";
  read-only = [ "list" "download" "copy" ];
  folders = {
    backedup.path = "/data/home/backedup";
    # Mounted where it already is in each home, as SFTPGo creates a mount's directory
    homes = {
      path = "/data/home";
      mounts = [ { virtual_path = "/Backed up/${display-name}"; subpath = "${username}/Backed up/${display-name}"; } ];
    };
    shared = {
      path = "/data/home/shared";
      mounts = [ { virtual_path = "/Shared"; } { virtual_path = "/Public"; subpath = display-name; } ];
      permissions = { "/Shared" = read-only; "/Shared/${display-name}" = [ "*" ]; };
    };
  } // lib.optionalAttrs config.services.immich.enable {
    immich = {
      path = "${config.services.immich.mediaLocation}/library";
      mounts = [ { virtual_path = "/Photos"; subpath = username; } ];
      permissions."/Photos" = read-only;
    };
  } // lib.optionalAttrs config.services.paperless.enable {
    paperless = {
      path = "${config.services.paperless.mediaDir}/documents/archive";
      mounts = [ { virtual_path = "/Documents/Archive"; subpath = username; } ];
      permissions."/Documents/Archive" = read-only;
    };
  };
  user = {
    status = 1;
    inherit username;
    email = "{{.IDPFieldemail}}";
    home_dir = "/data/home/${username}";
    permissions = lib.mergeAttrsList ([ { "/" = [ "*" ]; } ] ++ lib.mapAttrsToList (_: folder: folder.permissions or { }) folders);
    virtual_folders = lib.concatLists (lib.mapAttrsToList (name: folder: map (mount: { inherit name; } // mount) (folder.mounts or [ ])) folders);
  };
  # Entries are matched by name, so renaming one leaves the old one in the database
  data = {
    version = 17;
    folders = lib.mapAttrsToList (name: folder: { inherit name; mapped_path = folder.path; }) folders;
    event_actions = [ {
      name = "Auto-create users";
      type = 13; # identity provider account check
      options.idp_config = { mode = 0; template_user = builtins.toJSON user; }; # create or update
    } ];
    event_rules = [ {
      name = "Auto-create OIDC user";
      status = 1;
      trigger = 7; # identity provider login
      conditions.idp_login_event = 1; # users, not admins
      actions = [ { name = "Auto-create users"; order = 1; relation_options.execute_sync = true; } ];
    } ];
  };
in {
  site.apps.sftpgo.enabled = true;

  site.unfree = [ "sftpgo" ];

  services.sftpgo = {
    enable = true;
    user = sftpgo-user;
    group = "users";
    package = sftpgo-pkg;
    extraReadWriteDirs = [ "/data/home" ];
    dataDir = app.dir;
    loadDataFile = pkgs.writeText "sftpgo-data.json" (builtins.toJSON data);
    settings = {
      common = {
        upload_mode = 2;
        defender.enabled = true;
        proxy_protocol = 1;
        proxy_allowed = [ "127.0.0.1" ];
        proxy_skipped = [ ];
      };
      data_provider = {
        driver = "sqlite";
        name = "sftpgo.db";
        create_default_admin = true;
        password_hashing = {
          algo = "argon2id";
          argon2_options = {
            memory = 65536;
            iterations = 3;
            parallelism = 4;
          };
        };
        password_caching = true;
      };
      webdavd.bindings = [
        {
          address = "127.0.0.1";
          port = app.ports.webdav.port;
          prefix = webdav-prefix;
          client_ip_proxy_header = "X-Forwarded-For";
          proxy_allowed = [ "127.0.0.1" ];
        }
      ];
      sftpd.bindings = [
        {
          port = app.ports.sftp.port;
          address = "0.0.0.0";
        }
      ];
      httpd.bindings = [
        {
          address = "127.0.0.1";
          enable_https = false;
          port = app.port;
          client_ip_proxy_header = "X-Forwarded-For";
          enable_web_admin = true;
          enable_web_client = true;
          enable_rest_api = true;
          enabled_login_methods = 6; # 0 = Anything, 1 = OIDC Admin, 2 = OIDC User, 4 = Form Admin, 8 = Form User
          proxy_allowed = [ "127.0.0.1" ];
          oidc = {
            client_id = "sftpgo";
            client_secret_file = app.auth.clients.sftpgo.secret.credential;
            config_url = config.site.apps.authelia.url;
            redirect_base_url = app.url;
            scopes = [ "openid" "email" "profile" "groups" ];
            query_userinfo = true;
            username_field = "preferred_username";
            custom_fields = [ "name" "email" ];
          };
          branding = {
            web_client = {
              name = "${config.site.domain}";
              short_name = "Files Web";
            };
            web_admin.short_name = "Files Admin";
          };
        }
      ];
    };
  };

  users.users.${sftpgo-user}.extraGroups =
    (lib.optional config.services.immich.enable "immich") ++
    (lib.optional config.services.paperless.enable "paperless");

  # Its unit won't start without this. The colons leave one that exists as it is.
  systemd.tmpfiles.rules = [ "d /data/home :0770 :${sftpgo-user} :users - -" ];

  services.authelia-online.units = [ "sftpgo" ];
  systemd.services.sftpgo = {
    environment.SFTPGO_LOADDATA_MODE = "0"; # update what already exists
    serviceConfig = {
      ExecStart = lib.mkForce sftpgo-exec;
      UMask = lib.mkForce "0007";
      Restart = "always";
      RestartSec = 5;
    };
  };

  services.caddy.virtualHosts.${app.domain}.extraConfig =
    ''
    encode
    header -Alt-svc
    @webdav path ${webdav-prefix} ${webdav-prefix}/*
    handle @webdav {
        reverse_proxy 127.0.0.1:${toString app.ports.webdav.port}
    }
    '';
}
