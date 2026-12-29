# The installer image. Whoever holds the key in key-file can sign in as root
{ repo-url, key-file }:

{ pkgs, modulesPath, ... }:

{
  imports = [ "${modulesPath}/installer/cd-dvd/installation-cd-minimal-new-kernel-no-zfs.nix" ];
  boot.supportedFilesystems = [ "bcachefs" ];
  environment.systemPackages = with pkgs; [
    bash
    bcachefs-tools
    btrfs-progs
    curl
    clevis
    git
    gptfdisk
    gum
    util-linux
  ];
  users.users.root.openssh.authorizedKeys.keyFiles = [ key-file ];
  systemd.services.clone-repo = {
    description = "Clone installation repository";
    after = [ "network-online.target" ];
    wants = [ "network-online.target" ];
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${pkgs.git}/bin/git clone ${repo-url} /root/conf";
    };
  };
  nix.settings = {
    experimental-features = [ "nix-command" "flakes" ];
    accept-flake-config = true; # the repository is the site's own
  };
}
