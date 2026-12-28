# What the installer puts on a host: its hardware, the base system and Tailscale, enough to boot,
# be reached and be deployed to. Without site.hosts nothing is any host's, so it holds no secrets.
{ inputs, site-lib }:

name: { setup, site }:

let
  inherit (inputs.nixpkgs) lib;
  modules = site-lib.modules-by-name;
  hardware = lib.filter (module: lib.isPath module && lib.hasPrefix "hardware-" (baseNameOf module)) setup.modules;
in lib.nixosSystem {
  system = "x86_64-linux";
  specialArgs = { inherit inputs site-lib; };
  modules = site-lib.site-modules ++ (if hardware == [ ]
    then throw "conf/hosts.nix gives ${name} no hardware- module; add the one for its machine" else hardware) ++ [
    inputs.agenix.nixosModules.default
    inputs.flake-utils-plus.nixosModules.autoGenFromInputs
    ./.
    modules.system
    modules.tailscale
    {
      networking.hostName = name;
      site = {
        inherit (site) domain server;
        ports = { ssh.hosts = [ name ]; tailscale.hosts = [ name ]; };
        confine.mode = "off";
        meilisearch.host = name;
      };
    }
  ];
}
