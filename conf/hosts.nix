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
        adguard-home
        authelia
        lldap
        # beszel-hub
        data-mounts
        data-protection
        drive-health
        drive-import
        fan-control
        front-screen
        hardware-nas
        home-assistant
        immich
        monitoring
        notify
        sftpgo
        storage-limits
      ];
    };
  };
}
