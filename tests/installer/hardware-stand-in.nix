# Gives each evaluated site different secrets, and a placeholder unlock file. The hardware- prefix
# includes it in the minimal system
{ inputs, lib, ... }:

let
  secret = builtins.toFile "secret" inputs.self.rev;
  with-file = option: lib.mkOption {
    type = lib.types.attrsOf (lib.types.submodule { ${option} = lib.mkForce secret; });
  };
in {
  options.age.secrets = with-file "file";
  options.boot.initrd.clevis.devices = with-file "secretFile";
}
