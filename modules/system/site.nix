{ config, lib, site-lib, ... }:

let
  inherit (site-lib) public;
in {
  config.site.secrets = lib.mkIf (config.site.server.admin.hashedPassword == null) {
    admin-password-hash = {
      kind = "credential";
      description = "The admin user's password for the server's own screen, hashed: run `mkpasswd -m yescrypt` and paste what it prints";
    };
  };
  config.site.ports = {
    ssh = public 22 "sshd";
    mdns = public 5353 (lib.mkDefault "systemd-resolved") // { protocols = [ "udp" ]; hosts = lib.mkDefault [ ]; };
  };
}
