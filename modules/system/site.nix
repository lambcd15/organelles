{ config, lib, site-lib, ... }:

let
  inherit (site-lib) public;
in {
  config.site.ports = {
    ssh = public 22 "sshd";
    mdns = public 5353 (lib.mkDefault "systemd-resolved") // { protocols = [ "udp" ]; hosts = lib.mkDefault [ ]; };
  };
}
