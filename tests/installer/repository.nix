# An example site repository, as described in README.org, and the framework as its flake input
{ pkgs, settings, key, secrets-in-use }:

let
  inherit (pkgs) lib;
  framework = lib.fileset.toSource {
    root = ../..;
    fileset = lib.fileset.unions [ ../../flake.nix ../../flake.lock ../../apps ../../conf ../../modules ../../secrets/scripts ../../site ];
  };
  framework-url = "https://code.tecosaur.net/tec/organelles";
  flake = pkgs.writeText "flake.nix" ''
    {
      inputs.organelles.url = "git+${framework-url}";
      nixConfig.sandbox = "relaxed";
      outputs = { self, organelles }: organelles.lib.mkSite {
        inherit self;
        conf = ./conf;
        secrets = ./secrets;
        modules = [ ./modules ];
      };
    }
  '';
  # The lock file, except for the framework's hash, which is only known once built. Nix uses the store
  # path of an input if it already exists
  lock = let
    ours = lib.importJSON ../../flake.lock;
    below = lib.mapAttrs (_: input: if lib.isList input then [ "organelles" ] ++ input else input);
    nodes = lib.mapAttrs (_: node: node // lib.optionalAttrs (node ? inputs) { inputs = below node.inputs; }) ours.nodes;
  in {
    inherit (ours) version;
    root = "root";
    nodes = removeAttrs nodes [ ours.root ] // {
      organelles = {
        inherit (nodes.${ours.root}) inputs;
        locked = { type = "git"; url = framework-url; rev = lib.fixedWidthString 40 "1" ""; revCount = 1; lastModified = 1; };
        original = { type = "git"; url = framework-url; };
      };
      root.inputs.organelles = "organelles";
    };
  };
  secrets = map (path: ../secrets + "/${path}") (lib.filter (path: builtins.pathExists (../secrets + "/${path}"))
    secrets-in-use);
  secret-files = lib.fileset.toSource {
    root = ../secrets;
    fileset = lib.fileset.union (lib.fileset.unions secrets) (lib.fileset.fileFilter (file: !file.hasExt "age" && !file.hasExt "nix") ../secrets);
  };
in {
  inherit framework;
  repository = pkgs.runCommandLocal "repository" { nativeBuildInputs = [ pkgs.nix pkgs.jq ]; } ''
    mkdir -p $out/conf $out/modules
    cp ${flake} $out/flake.nix
    jq --arg hash "$(nix-hash --type sha256 --sri ${framework})" '.nodes.organelles.locked.narHash = $hash' \
      ${pkgs.writeText "flake.lock" (builtins.toJSON lock)} > $out/flake.lock
    cp ${./hosts.nix} $out/conf/hosts.nix
    cp ${pkgs.writeText "site.nix" (lib.generators.toPretty { } settings)} $out/conf/site.nix
    cp ${../modules/hardware-nas-vm.nix} $out/modules/hardware-nas-vm.nix
    cp -r --no-preserve=mode ${secret-files} $out/secrets
    echo '{ admin = "${key}"; hosts.alpha = "${key}"; }' > $out/secrets/recipients.nix
  '';
}
