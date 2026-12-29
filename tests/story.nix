# Creates a test that deploys a series of sites to the same machines. Scripts use the helpers in story.py
{ lib, pkgs }:

{ name, sites, script
, memory ? 4096 # for each machine, in MB
, machine ? { } # extra configuration for each machine
, internet ? { } # extra configuration for `outside`
, every-push ? false # run on every push, rather than weekly
, large ? false # needs extra disk space on a hosted runner
}:

let
  hosts = lib.unique (lib.concatMap (site: lib.attrNames site.nixosConfigurations) (lib.attrValues sites));
  name-of = endpoint: "${endpoint.group}: ${endpoint.name}";
  described = site: let
    configs = lib.mapAttrs (_: system: system.config) site.nixosConfigurations;
    primary = (lib.head (lib.attrValues configs)).site.databases.primary;
    main = configs.${primary};
  in {
    hosts = lib.mapAttrs (_: config: { system = config.system.build.toplevel; }) configs;
    status-port = main.site.apps.gatus.port;
    promised = map name-of main.services.gatus.settings.external-endpoints;
    served = lib.remove "*.${main.site.domain}" (lib.unique (map (name: if name == "@" then main.site.domain else "${name}.${main.site.domain}")
      (lib.concatLists (lib.attrValues main.site.dns.served))));
    # Gatus checks these itself, every few minutes
    polled = map name-of main.services.gatus.settings.endpoints;
  };
  systems = lib.mapAttrs (_: described) sites;
  # Has a host key, but no site deployed
  bare = host: {
    imports = [ ./modules/hardware-vm.nix machine ];
    options.site.server.host = lib.mkOption { default = host; };
    config = {
      virtualisation.memorySize = memory;
      virtualisation.additionalPaths = lib.mapAttrsToList (_: site: site.hosts.${host}.system) (lib.filterAttrs (_: site: site.hosts ? ${host}) systems);
      networking.useNetworkd = true;
      systemd.tmpfiles.rules = [ "C /etc/ssh/ssh_host_ed25519_key 0600 root root - ${./key}" "C /etc/ssh/ssh_host_ed25519_key.pub 0644 root root - ${./key.pub}" ];
      environment.systemPackages = [ pkgs.kexec-tools ];
    };
  };
in pkgs.testers.runNixOSTest {
  inherit name;
  nodes = lib.genAttrs hosts bare // {
    outside = { imports = [ ./outside internet ]; environment.systemPackages = [ pkgs.lldap ]; };
  };
  skipTypeCheck = true;
  testScript = ''
    import json
    machines = { ${lib.concatMapStringsSep ", " (host: ''"${host}": ${host}'') hosts} }
    systems = json.loads(${builtins.toJSON (builtins.toJSON systems)})
    ${builtins.readFile ./story.py}
    ${builtins.readFile ./outside/client.py}
    ${builtins.readFile ./people.py}
    start_all()
    for unit in ["outside.service", "caddy.service"]:
        outside.wait_for_unit(unit)
    for machine in machines.values():
        machine.wait_for_unit("multi-user.target")


    # a function, so that variables in the script cannot overwrite the helpers
    def story():
        ${lib.replaceStrings [ "\n" ] [ "\n    " ] script}


    story()
  '';
}
