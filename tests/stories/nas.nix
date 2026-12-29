# A home NAS: one host with a data drive
{ sites, ... }:

let
  nas = modules: sites.lone (by-name: with by-name; [ data-mounts ../modules/drive.nix authelia lldap site-root sftpgo ] ++ modules by-name) { };
in {
  every-push = true;
  machine.imports = [ ../modules/drive.nix ];
  sites = {
    # simulates a reinstalled host
    mistaken = nas (_: [ ({ lib, ... }: { age.secrets.wg-alpha.file = lib.mkForce ./nas/another-hosts-key.age; }) ]);
    corrected = nas (_: [ ]);
    grown = nas (by-name: with by-name; [ lyrion speedtest syncthing transmission vaultwarden ]);
  };
  script = ''
    with subtest("A deploy with secrets the host cannot decrypt is refused"):
        before = alpha.succeed("readlink -f /run/current-system")
        said = activate("mistaken", "alpha", timeout=30, may_fail=True)
        assert "alpha cannot decrypt secrets/keys/wg-alpha.age." in said and "ssh-ed25519" in said, said
        assert alpha.succeed("readlink -f /run/current-system") == before

    # The deploy must succeed without DNS records or certificates
    provider_fails("error")
    activate("corrected", "alpha", timeout=120)
    provider_recovers()
    healthy()

    with subtest("Signing in to SFTPGo creates an account with its folders"):
        def open_files(name):
            sign_in(name)
            address = visit("https://files.example.org/web/client/oidclogin", name)[1]
            assert address.startswith("https://files.example.org/web/client/files"), address

        for name in ["ada", "bob"]:
            add_person(name, "sftpgo", display_name=f"{name.title()} Example")
            open_files(name)
        listed = lambda path: {entry["name"] for entry in json.loads(visit(f"https://files.example.org/web/client/dirs?path={path}", "ada")[2])}
        assert {"Shared", "Public", "Backed up"} <= listed("/")
        assert listed("/Backed%20up") == {"Ada Example"}
        alpha.succeed("echo hello | tee '/data/home/shared/Ada Example/note' '/data/home/ada/Backed up/Ada Example/note'")
        for path in ["/Public", "/Shared/Ada%20Example", "/Backed%20up/Ada%20Example"]:
            assert "note" in listed(path), path

    alpha.succeed("echo kept > /data/home/marker")
    deploy("grown")
    reboot(crash=True)
    alpha.succeed("grep kept /data/home/marker")
  '';
}
