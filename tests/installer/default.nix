# Installs a host on blank drives, deploys to it, replaces its boot drive, and removes a data drive
{ pkgs, inputs, mkSite }:

let
  inherit (pkgs) lib;
  key = lib.trim (builtins.readFile ../key.pub);
  settings = {
    domain = "example.org";
    dns.provider = "cloudflare";
    server.admin.authorizedKeys = [ key ];
  };
  inherit (import ./repository.nix {
    inherit pkgs settings key;
    inherit (stand-in.nixosConfigurations.alpha.config.site) secrets-in-use;
  }) framework repository;

  # The same site evaluated here, to find what the machines need in order to build it offline
  stand-in-site = lastModified: outPath: let
    outputs = mkSite {
      self = outputs // { inherit lastModified outPath; rev = toString lastModified; _type = "flake"; inputs = { }; };
      secrets = ../secrets;
      modules = [ ../modules ];
      conf.site = settings;
      conf.hosts = by-name: let written = import ./hosts.nix by-name; in
        lib.recursiveUpdate written { hosts.alpha.modules = written.hosts.alpha.modules ++ [ ./hardware-stand-in.nix ]; };
    };
  in outputs;
  stand-in = stand-in-site 1 ../modules;
  other-stand-in = stand-in-site 2 ../secrets;
  to-build = drvs: import ./offline.nix { inherit pkgs; } (drvs stand-in) (drvs other-stand-in);
  sources = let
    all = input: [ input.outPath ] ++ lib.concatMap all (lib.attrValues (input.inputs or { }));
  in [ "${framework}" ] ++ lib.unique (lib.concatMap all (lib.attrValues (removeAttrs inputs [ "self" ])));

  offline = {
    nix.settings = {
      substituters = lib.mkForce [ ];
      hashed-mirrors = null;
      connect-timeout = 1;
      flake-registry = "";
    };
  };
  # The drives persist between machines. A data drive is only attached if its image exists
  machine = {
    virtualisation = {
      memorySize = 3072;
      cores = 4;
      diskImage = null;
      useEFIBoot = true;
      tpm.enable = true;
      qemu.options = [
        "-drive if=none,id=boot,file=boot.img,format=raw,discard=unmap,cache=unsafe -device nvme,drive=boot,serial=boot"
        "-device ahci,id=sata"
      ] ++ map (n: "$(test -e data${n}.img && echo -drive if=none,id=data${n},file=data${n}.img,format=raw,discard=unmap,cache=unsafe -device ide-hd,drive=data${n},bus=sata.${n})") [ "0" "1" ];
    };
  };
in pkgs.testers.runNixOSTest {
  name = "installer";
  globalTimeout = 30 * 60;
  # The installer image sets its own overlay
  node.pkgsReadOnly = false;

  nodes = {
    desk = { pkgs, ... }: {
      imports = [ offline ];
      virtualisation = { memorySize = 4096; cores = 4; };
      virtualisation.additionalPaths = sources ++ [ repository ] ++ to-build (site: [
        site.deploy.nodes.alpha.profiles.system.path
        site.devShells.x86_64-linux.default
        site.apps.x86_64-linux.secrets.program
      ] ++ lib.attrValues site.checks.x86_64-linux);
      nix.package = pkgs.nixVersions.latest;
      nix.settings.experimental-features = [ "nix-command" "flakes" ];
      services.gitDaemon = { enable = true; basePath = "/srv/git"; exportAll = true; };
      networking.firewall.allowedTCPPorts = [ 9418 ];
      systemd.tmpfiles.rules = [ "d /srv/git" "C /root/.ssh/id_ed25519 0600 root root - ${../key}" ];
      programs.ssh.extraConfig = ''
        StrictHostKeyChecking accept-new
        AddressFamily inet
      '';
      programs.git = {
        enable = true;
        config = {
          user = { name = "admin"; email = "admin@example.org"; };
          init.defaultBranch = "main";
          safe.directory = "*";
        };
      };
    };

    installer = {
      imports = [ offline machine (import ../../site/installer-image.nix { repo-url = "git://desk/site"; key-file = ../key.pub; }) ];
      # Trivial derivations would otherwise be rebuilt in the new system's store
      nix.settings.always-allow-substitutes = true;
      virtualisation.additionalPaths = sources ++ [ stand-in.apps.x86_64-linux.install.program ]
        ++ to-build (site: [ site.minimalConfigurations.alpha.config.system.build.toplevel ]);
      environment.systemPackages = [ pkgs.tmux ];
    };

    alpha = {
      imports = [ machine ];
      virtualisation = {
        useBootLoader = true;
        useDefaultFilesystems = false;
        efi.keepVariables = false;
        fileSystems."/" = { device = "none"; fsType = "tmpfs"; };
      };
    };
  };

  testScript = ''
    import os, shlex, time
    from datetime import timedelta

    passphrase = "tests only"
    marker = "/var/lib/vaultwarden/sends/marker"
    os.environ["NIX_SWTPM_DIR"] = str(installer.state_dir / "tpm")
    alpha.state_dir = installer.state_dir
    alpha.efi_vars_path = installer.efi_vars_path

    def blank(drive, gigabytes):
        path = installer.state_dir / f"{drive}.img"
        path.unlink(missing_ok=True)
        with path.open("wb") as image:
            image.truncate(gigabytes << 30)

    def screen(lines=0):
        return installer.execute(f"tmux capture-pane -pJ -t install -S -{lines}")[1].strip()

    def answer(question, *keys, timeout=timedelta(seconds=30)):
        "Waits for a question of the installer's and types an answer"
        deadline, shown = time.time() + timeout.seconds, ""
        while question not in shown:
            assert "\nENDED" not in shown and time.time() < deadline, f"no “{question}” in:\n{shown}"
            time.sleep(0.3)
            if (now := screen()) != shown:
                shown = now
                print(shown.splitlines()[-1] if shown else "")
        for key in keys:
            installer.succeed(f"tmux send-keys -t install {shlex.quote(key)}")

    def begin_install():
        installer.start()
        installer.wait_until_succeeds("test -e /root/conf/flake.nix", timeout=timedelta(seconds=30))
        installer.succeed("tmux new-session -d -s install -x 150 -y 50 -c /root bash -l")
        answer("root@", "cd conf && nix run .#install; echo ENDED", "Enter")
        answer("System designation", "Enter", timeout=timedelta(minutes=3))
        answer("Select boot drive", "nvme", "Enter", timeout=timedelta(minutes=3))
        answer("Root partition size", "10", "Enter")

    def finish_install():
        answer("Join a tailnet?", "n")
        answer("Proceed with NixOS install?", "y")
        answer("Installation complete, shutdown now?", "y", timeout=timedelta(minutes=10))
        installer.wait_for_shutdown(timedelta(minutes=1))

    def on_alpha(command):
        return desk.succeed(f"ssh admin@alpha {shlex.quote(command)}", timeout=timedelta(minutes=1)).strip()

    def boot_installed():
        "Boots with nobody at the keyboard, and checks that all it should mount and run does"
        alpha.start()
        desk.wait_until_succeeds("ssh -o ConnectTimeout=2 admin@alpha true", timeout=timedelta(minutes=2))
        assert on_alpha("findmnt -no FSTYPE /data") == "bcachefs", "/data isn't mounted"
        check_running()

    def check_running():
        on_alpha("systemctl is-system-running --wait >&2 || { systemctl --failed >&2; exit 1; }")

    def shut_down():
        # ssh may be disconnected before it reports success
        desk.execute("ssh admin@alpha sudo systemctl poweroff")
        alpha.wait_for_shutdown(timedelta(minutes=1))

    def in_repository(*commands):
        for command in commands:
            desk.succeed(f"cd /root/site && {command}", timeout=timedelta(minutes=10))

    def publish():
        in_repository("git add -A", "git commit -qm Site", "git push -q origin HEAD")

    def deploy():
        in_repository("nix develop -c deploy .#alpha")
        check_running()
        on_alpha("systemctl is-active vaultwarden")

    with subtest("Create a repository without an unlock file"):
        desk.wait_for_unit("multi-user.target")
        desk.succeed(
            "git init -q --bare /srv/git/site",
            "git clone -q /srv/git/site /root/site",
            "cp -r --no-preserve=mode ${repository}/. /root/site",
        )
        publish()

    with subtest("Install on blank drives"):
        blank("boot", 12)
        blank("data0", 3)
        blank("data1", 3)
        begin_install()
        answer("Select warm data drives", "C-a", "Enter")
        answer("Use these drives for warm data?", "y")
        answer("Encrypt data drives?", "y")
        answer("Data filesystem encryption key", passphrase, "Enter")
        answer("Confirm password", passphrase, "Enter")
        answer("Tang server", "Enter")
        answer("Is the Clevis JWE file committed and pushed?", timeout=timedelta(minutes=1))
        jwe = "".join(screen(60).split("== Clevis JWE token ==")[1].split())
        desk.succeed(f"echo {jwe} > /root/site/secrets/keys/clevis-alpha.jwe")
        publish()
        installer.succeed("tmux send-keys -t install y")
        answer("Enter passphrase", passphrase, "Enter", timeout=timedelta(minutes=1))
        finish_install()

    with subtest("Boot the installed system"):
        boot_installed()
        host_key = on_alpha("cat /etc/ssh/ssh_host_ed25519_key.pub")

    with subtest("Deploy the whole host"):
        recipient = " ".join(host_key.split()[:2])
        in_repository(
            f"sed -i 's#hosts.alpha = .*#hosts.alpha = \"{recipient}\"; }}#' secrets/recipients.nix",
            "nix run .#secrets -- agenix -r",
        )
        publish()
        deploy()
        on_alpha(f"echo kept | sudo -u vaultwarden tee {marker}")
        uid = on_alpha("id -u vaultwarden")

    with subtest("Replace the boot drive"):
        shut_down()
        blank("boot", 12)
        begin_install()
        answer("Data filesystem already exists, overwrite?", "n")
        answer("Enter passphrase", passphrase, "Enter", timeout=timedelta(minutes=1))
        answer("Reuse from the previous install", "Enter")
        finish_install()
        boot_installed()
        assert f'"vaultwarden":{uid}' in on_alpha("cat /var/lib/nixos/uid-map"), "vaultwarden lost its uid"
        deploy()
        assert on_alpha(f"sudo -u vaultwarden cat {marker}") == "kept", "vaultwarden lost its data"

    with subtest("Remove a data drive"):
        shut_down()
        (installer.state_dir / "data0.img").unlink()
        boot_installed()
        assert "sdb" not in on_alpha("lsblk -dno NAME"), "the data drive was not removed"
        assert on_alpha(f"sudo -u vaultwarden cat {marker}") == "kept", "vaultwarden lost its data"
  '';
}
