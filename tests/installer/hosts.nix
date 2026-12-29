modules: with modules; {
  common = [ ];
  hosts.alpha = {
    server = {
      authoritative = true;
      deploy-address = "alpha";
    };
    modules = [ data-mounts hardware-nas-vm vaultwarden ];
  };
}
