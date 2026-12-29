# The machines of this site, and what each runs
modules: with modules; {
  common = [
    # beszel-agent
    zsh
  ];
  hosts = {
    spitfire = {
      server = {
        authoritative = true;
        deploy-address = "192.168.0.201";
      };
      modules = [
        authelia
        lldap
        # beszel-hub
        data-mounts
        hardware-nas
        home-assistant
        immich
        sftpgo
        storage-limits
      ];
    };
  };
}
