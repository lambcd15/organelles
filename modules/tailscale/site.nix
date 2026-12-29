{ config, lib, site-lib, ... }:

let
  inherit (site-lib) local public;
  inherit (config.site) apps domain tailnet;
in {
  options.site.tailnet = {
    shared-apps = lib.mkOption {
      type = lib.types.listOf (lib.types.enum (lib.attrNames apps));
      default = [ ];
      example = [ "immich" ];
      description = ''
        On a site whose domain is a tailnet's, the apps to share with people in
        other tailnets. Only machines can be shared, so each becomes one, rather
        than a Tailscale Service, as does Authelia, which they sign in through.
        After deploying a change to this list:

        1. In Tailscale's admin console, delete the Services these replace, to
           free their names.
        2. On the host, run `sudo tailnet-login`, and sign in at each link as
           yourself, not with a tag.
        3. In the admin console, disable key expiry for each new machine, then
           share it, and `auth` too if the app signs in through Authelia.

        Each person also needs an account in LLDAP, in the app's group.
      '';
    };
    nodes = lib.mkOption {
      type = lib.types.attrsOf lib.types.attrs;
      readOnly = true;
      default = lib.listToAttrs (lib.imap1 (i: name: lib.nameValuePair name {
        domain = "${name}.${domain}";
        user = "ts-${name}";
        port = tailnet.redirect-port + i;
      }) (lib.unique (map (app: lib.removeSuffix ".${domain}" apps.${app}.domain)
        (tailnet.shared-apps ++ lib.optional (tailnet.shared-apps != [ ] && apps.authelia.enabled) "authelia"))));
      description = ''
        The machine each shared app is, by its name in the tailnet: the user its
        tailscaled runs as, and the port where Caddy serves only that app.
      '';
    };
    redirect-port = lib.mkOption {
      type = lib.types.port;
      default = 8480;
      description = "Where Caddy redirects the shared apps' HTTP to HTTPS; the ports of their machines follow it";
    };
  };
  config.site.ports = {
    tailscale = public 41641 "tailscaled" // { protocols = [ "udp" ]; };
  } // lib.optionalAttrs (tailnet.nodes != { }) {
    tailnet-redirect = local tailnet.redirect-port "caddy" [ ]
      // { client-users = lib.mapAttrsToList (_: node: node.user) tailnet.nodes; };
  } // lib.mapAttrs' (name: node: lib.nameValuePair "tailnet-${name}"
    (local node.port "caddy" [ ] // { client-users = [ node.user ]; })) tailnet.nodes;
  config.site.secrets = lib.mkIf config.site.apps.headscale.enabled {
    tailscale-preauth = {
      kind = "credential";
      description = "Headscale pre-auth key, created with `headscale preauthkeys create` once Headscale is running";
      optional = true;
      units = [ "tailscaled-autoconnect" ];
    };
  };
}
