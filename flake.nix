{
  description = "Deployable system configurations";

  inputs = {
    nixpkgs.url = github:NixOS/nixpkgs/nixos-unstable;
    flake-utils-plus.url = github:gytis-ivaskevicius/flake-utils-plus;
    agenix.url = "github:ryantm/agenix";
    # PR 35 lists Jellyfin 12.3 and 12.4; back to the default branch once merged
    declarative-jellyfin.url = "github:Sveske-Juice/declarative-jellyfin/pull/35/head";
    declarative-jellyfin.inputs.nixpkgs.follows = "nixpkgs";
    deploy-rs = {
      url = github:serokell/deploy-rs;
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  nixConfig.sandbox = "relaxed";

  outputs = inputs@{ self, nixpkgs, flake-utils-plus, agenix, ... }:
    let
      site-config = import ./site;
      site-lib = import ./site/lib.nix { inherit (nixpkgs) lib; };
      modules = flake-utils-plus.lib.exportModules (nixpkgs.lib.concatMap (root:
        nixpkgs.lib.mapAttrsToList (name: _: root + "/${name}") (builtins.readDir root)) [ ./apps ./modules ]);
      # What every site needs, each doing nothing where nothing calls for it; the rest is chosen in conf/hosts.nix
      core-modules = site-lib.site-modules [ ./apps ./modules ] ++ [ ./site/conf.nix ] ++ (with modules; [
        agenix.nixosModules.default
        caddy
        databases
        dns-pooler
        high-availability
        mail-relay
        meilisearch
        site-config
        status
        system
        tailscale
        wireguard-mesh
      ]);
      inherit (import ./conf/hosts.nix modules) common hosts;
      # Every host evaluated with its real site settings, short of what is
      # computed from all of them, for the facts one host's configuration
      # needs about the others.
      host-systems = nixpkgs.lib.mapAttrs
        (name: setup: (nixpkgs.lib.nixosSystem {
          system = "x86_64-linux";
          specialArgs = { inherit inputs site-lib; };
          modules = [ flake-utils-plus.nixosModules.autoGenFromInputs ] ++
                    core-modules ++ common ++ setup.modules ++
                    [ { site = host-site name setup; } ];
        }))
        hosts;
      # every host each app is enabled on, in order
      global-app-hosts = nixpkgs.lib.zipAttrs (nixpkgs.lib.mapAttrsToList (host: sys:
        nixpkgs.lib.mapAttrs (_: _: host)
          (nixpkgs.lib.filterAttrs (_: conf: conf.enabled) sys.config.site.apps))
        host-systems);
      global-port-hosts = nixpkgs.lib.mapAttrs (_: listener:
        nixpkgs.lib.filter (host:
          let services = host-systems.${host}.config.systemd.services;
          in services ? ${listener.unit} && services.${listener.unit}.enable)
          (builtins.attrNames hosts))
        (nixpkgs.lib.filterAttrs (_: listener: listener.hosts == null)
          (builtins.head (builtins.attrValues host-systems)).config.site.ports);
      global-enabled-apps = nixpkgs.lib.concatMapAttrs (host: sys: nixpkgs.lib.mapAttrs (app: conf: {
          enabled = true;
          inherit host;
          hosts = global-app-hosts.${app};
          serviceConfig = if conf.service == null then { } else sys.config.systemd.services.${conf.service}.serviceConfig;
        }) (nixpkgs.lib.filterAttrs (_: conf: conf.enabled) sys.config.site.apps))
        host-systems;
      global-status-units = nixpkgs.lib.mapAttrs (_: sys: sys.config.site.status.units) host-systems;
      # The names each host's Caddy serves, relative to the domain ("@" the
      # apex): a virtual host key may list several addresses, with a scheme or
      # port, and only those under the site domain are ours.
      global-served-names = nixpkgs.lib.mapAttrs (_: sys:
        let
          inherit (nixpkgs) lib;
          domain = sys.config.site.domain;
          relative = address:
            let host = lib.head (lib.splitString ":"
                  (lib.removePrefix "https://" (lib.removePrefix "http://" address)));
            in if host == domain then [ "@" ]
               else lib.optional (lib.hasSuffix ".${domain}" host) (lib.removeSuffix ".${domain}" host);
          addresses = key: lib.filter (a: a != "")
            (lib.splitString " " (lib.replaceStrings [ "," ] [ " " ] key));
        in lib.unique (lib.concatMap (key: lib.concatMap relative (addresses key))
          (lib.attrNames sys.config.services.caddy.virtualHosts)))
        host-systems;
      # One host's site settings, everything but what is computed across
      # hosts (global-enabled-apps, dns.served, status.fleet-units, ports).
      host-site = name: setup: {
        server = (setup.server or { }) // { host = name; };
        apps = setup.apps or { };
      };
      # every secret a host installs has its file, and every file a declaration
      secrets-declared = let
        inherit (nixpkgs) lib;
        systems = lib.attrValues self.nixosConfigurations;
        declared = (lib.head systems).config.site.secret-files;
        installed = lib.unique (lib.concatMap (sys: map (secret: secret.file) (lib.attrValues sys.config.age.secrets)) systems);
        files = lib.concatMap (dir: map (file: "${dir}/${file}")
          (lib.filter (lib.hasSuffix ".age") (builtins.attrNames (builtins.readDir (./secrets + "/${dir}")))))
          [ "keys" "credentials" "passwords" "oidc" ];
        problems = map (file: "${lib.removePrefix "${self}/" (toString file)}: declared, but there is no such file")
            (lib.filter (file: !builtins.pathExists file) installed)
          ++ map (path: "secrets/${path}: no site.nix declares it") (lib.filter (path: !(declared ? ${path})) files);
      in nixpkgs.legacyPackages.x86_64-linux.runCommand "secrets-declared" { } (if problems == [ ] then "touch $out" else ''
        printf '%s\n' ${lib.escapeShellArgs problems} >&2
        exit 1
      '');
    in flake-utils-plus.lib.mkFlake {
      inherit self inputs modules;

      hosts = (builtins.mapAttrs
        (name: setup: {
          specialArgs = { inherit inputs site-lib; };
          modules = core-modules ++ common ++ setup.modules ++ [ {
            # flake-utils-plus hands every host one shared nixpkgs, which ignores
            # the host's nixpkgs.config; use the instance built with it instead.
            nixpkgs.pkgs = nixpkgs.lib.mkForce host-systems.${name}.pkgs;
            nixpkgs.config = nixpkgs.lib.mkForce { };
            site = nixpkgs.lib.recursiveUpdate (host-site name setup) {
              apps = nixpkgs.lib.recursiveUpdate global-enabled-apps
                (host-site name setup).apps;
              dns.served = global-served-names;
              status.fleet-units = global-status-units;
              ports = nixpkgs.lib.mapAttrs (_: hosts: { inherit hosts; }) global-port-hosts;
            };
          } ];
        })
        hosts);

      deploy.nodes = (builtins.mapAttrs
        (name: _: {
          hostname = with self.nixosConfigurations.${name}.config.site;
            "${name}.${dns.host-domain}.${domain}";
          fastConnection = false;
          profiles.system = {
            sshUser = "admin";
            sshOpts = [ "-S" "none" ];
            path = inputs.deploy-rs.lib.x86_64-linux.activate.nixos self.nixosConfigurations."${name}";
            user = "root";
          };
        })
        hosts);

      outputsBuilder = (channels: {
        devShells.default = channels.nixpkgs.mkShell {
          name = "deploy";
          buildInputs = with channels.nixpkgs; [
            nixVersions.latest
            inputs.deploy-rs.packages.${system}.default
          ];
        };
      });

      checks = builtins.mapAttrs (system: deployLib: deployLib.deployChecks self.deploy
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") { inherit secrets-declared; }) inputs.deploy-rs.lib;
    };
}
