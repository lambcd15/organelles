modules: with modules; {
  common = [
    hardware-vm
    # e1d7dfb3 requires the FIDO metadata to start. Remove this after the next release
    ({ lib, ... }: { services.authelia.instances.main.settings.webauthn.metadata.enabled = lib.mkForce false; })
  ];
  hosts.alpha = {
    server.authoritative = true;
    modules = [ authelia lldap forgejo rustical site-root ];
  };
}
