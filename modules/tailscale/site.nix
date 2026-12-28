{ config, lib, site-lib, ... }:

let
  inherit (site-lib) local public;
  inherit (config.site) apps domain tailnet;
in {
  options.site.tailnet = {
    shared-apps = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "immich" ];
      description = ''
        On a site within a tailnet, apps that are machines of their own there
        rather than Tailscale Services, since only a machine can be shared with
        another tailnet. Authelia joins them, for signing in to them.
      '';
    };
    nodes = lib.mkOption {
      type = lib.types.attrsOf lib.types.attrs;
      readOnly = true;
      default = lib.listToAttrs (lib.imap0 (i: name: lib.nameValuePair name {
        domain = "${name}.${domain}";
        user = "ts-${name}";
        port = tailnet.redirect-port + 1 + i;
      }) (lib.unique (map (app: lib.removeSuffix ".${domain}" apps.${app}.domain)
        (lib.optionals (tailnet.shared-apps != [ ]) (tailnet.shared-apps ++ [ "authelia" ])))));
      description = ''
        The machine each shared app is, by its name in the tailnet: the user its
        tailscaled runs as, and the port where Caddy serves that app and no other.
      '';
    };
    redirect-port = lib.mkOption {
      type = lib.types.port;
      default = 8480;
      description = "Where Caddy redirects the shared apps' HTTP to HTTPS; the port of each app's machine follows it";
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
      description = "Tailscale pre-auth key";
      units = [ "tailscaled-autoconnect" ];
    };
  };
}
