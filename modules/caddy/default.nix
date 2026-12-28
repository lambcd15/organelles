{ config, lib, pkgs, ... }:

# Caddy, and each app's virtual host: its branding first, then a proxy to its port. Branding
# goes first since Caddy keeps the source order of handles it cannot rank by a single path.

let
  inherit (config.site) databases dns;
  # Each provider's plugin, with the hash of Caddy's source holding it and the others below
  dns-plugin = {
    bunny = { version = "v1.2.0"; hash = "sha256-bvnbo/2YAxuzOL6Avfm5zd0RZLkYEg3I+yFxWx1HatY="; };
    cloudflare = { version = "v0.2.4"; hash = "sha256-Dmr2QgD2BJlm7PzUG4SOF0b1t1+3TN99zq7Y5QZvdHo="; };
    tailscale.hash = "sha256-oafndkFjIdobeFdsOwzuBkNKkzBmEUcbHqyDuWPZC48=";
  }.${dns.provider};
  this-host = config.site.server.host;
  # hosts is filled only in the flake's final evaluation; before it, enabled says what runs here
  runs-here = app: if app.hosts == [ ] then app.enabled else lib.elem this-host app.hosts;
  # Requests are the only probes, so nothing is asked while the first is well: one that cannot
  # connect tries the next, and one answered as down or starting passes that instance over for
  # a while, after relaying that answer.
  # The dial timeout bounds what an unreachable host costs, and the try duration rides out a
  # changeover, when every instance may refuse for a few seconds.
  failover = ''
    lb_policy first
    lb_try_duration 15s
    fail_duration 10s
    unhealthy_status 502 503 504
    transport http {
        dial_timeout 2s
    }
  '';
  # An app's instances: this host's first, unless it prefers the primary, then in preference order
  instances = app: let
    hosts = lib.unique (lib.optional (!app.prefersPrimary && lib.elem this-host app.hosts) this-host
      ++ lib.filter (host: lib.elem host app.hosts) databases.hosts ++ app.hosts);
  in if lib.length hosts < 2 then [ ":${toString app.port}" ]
    else map (host: "${host}.internal:${toString app.port}") hosts;
  balancing = upstreams: lib.optionalString (lib.length upstreams > 1) failover;
  proxy-to = upstreams: ''
    reverse_proxy ${toString upstreams} {
        ${balancing upstreams}
    }
  '';
  upstream = app: let to = instances app; in { to = toString to; balancing = balancing to; };
  reverse-proxy = app: if app.followsPrimary then databases.primary-proxy app.port else proxy-to (instances app);
  branding-handle = path: file: let
    directory = lib.hasSuffix "/" file;
    prefix = lib.removeSuffix "/" (lib.head (builtins.match "([^*]*/).*" path));
  in ''
    handle ${path} {
        root * ${config.site.assets}/${if directory then lib.removeSuffix "/" file else dirOf file}
        ${if !directory then "rewrite * /${baseNameOf file}"
          else lib.optionalString (prefix != "") "uri strip_prefix ${prefix}"}
        file_server
    }
  '';
  apps = lib.filter (app: runs-here app && (app.proxy || app.branding != { })) (lib.attrValues config.site.apps);
  authelia = upstream config.site.apps.authelia;
in {
  options.site = {
    proxy-to = lib.mkOption {
      type = lib.types.functionTo lib.types.lines;
      readOnly = true;
      default = proxy-to;
      description = "A Caddy directive proxying to a list of upstreams, tried in order where there are several";
    };
    upstream = lib.mkOption {
      type = lib.types.functionTo lib.types.attrs;
      readOnly = true;
      default = upstream;
      description = ''
        An app's instances for a Caddy proxy: `to`, this host's first, unless
        the app prefers the primary, then those in site.databases.hosts order, and
        their `balancing`, the settings trying them in order where there are several.
      '';
    };
    proxy = lib.mkOption {
      type = lib.types.functionTo lib.types.lines;
      readOnly = true;
      default = reverse-proxy;
      description = ''
        A Caddy directive proxying to an app by site.upstream, or to the
        serving member for an app that follows the primary.
      '';
    };
  };

  config.services.caddy = {
      enable = true;
      package = pkgs.caddy.withPlugins {
        plugins = lib.optional (dns-plugin ? version) "github.com/caddy-dns/${dns.provider}@${dns-plugin.version}" ++ [
          "github.com/tecosaur/caddy-fs-git@v0.0.0-20261101180219-0b62135bc0e2"
          "github.com/caddyserver/replace-response@v0.0.0-20250618171559-80962887e4c6"
          "github.com/mholt/caddy-l4@v0.1.2"
        ];
        inherit (dns-plugin) hash;
      };
      # Caddy asks Tailscale for a tailnet name's certificate by itself
      globalConfig = lib.mkIf (dns.provider != "tailscale")
        ''
        # The challenge check finds the zone's nameservers through these, not
        # the system resolver, whose cache can trail a nameserver change by
        # a day and wait on a provider no longer authoritative.
        cert_issuer acme {
            dns ${dns.provider} {file.${dns.key.credentials.caddy}}
            resolvers 1.1.1.1 8.8.8.8
        }
        '';
      # A Caddy snippet that can be imported to enable Authelia in front of a service
      # Taken from https://www.authelia.com/integration/proxies/caddy/#subdomain
      extraConfig = if config.services.authelia.instances.main.enable or false then ''
          (auth) {
              forward_auth ${authelia.to} {
                  uri /api/authz/forward-auth
                  copy_headers Remote-User Remote-Groups Remote-Email Remote-Name
                  ${authelia.balancing}
              }
          }
        '' else ''
          (auth) {
              forward_auth ${config.site.apps.authelia.url} {
                  header_up Host  {upstream_hostport}
                  uri /api/authz/forward-auth?rd=${config.site.apps.authelia.url}
                  copy_headers Remote-User Remote-Groups Remote-Email Remote-Name
              }
          }
        '';
      virtualHosts = lib.listToAttrs (map (app: lib.nameValuePair app.domain {
        extraConfig = lib.mkMerge (lib.optional (app.branding != { })
            (lib.mkBefore (lib.concatStrings (lib.mapAttrsToList branding-handle app.branding)))
          ++ lib.optional app.proxy (lib.mkAfter (reverse-proxy app)));
      }) apps) // {
        "*.${config.site.domain}" = lib.mkIf (config.site.server.authoritative && dns.provider != "tailscale") {
          extraConfig =
            ''
            respond "In the beginning, there was darkness." 404
            '';
        };
      };
  };
}
