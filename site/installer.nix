# The installer for a site's hosts, `nix run .#install`, and its image, `nix run .#installer-image`
{ pkgs }:

{
  install = pkgs.writeShellApplication {
    name = "install";
    meta.description = "Install a host, from the installer image";
    # The drives are laid out with the image's own tools, which match its kernel
    runtimeInputs = with pkgs; [ clevis curl git gum nixVersions.latest tailscale ];
    text = "exec bash ${./install.sh}";
  };
  installer-image = pkgs.writeShellApplication {
    name = "installer-image";
    meta.description = "Build the installer image";
    runtimeInputs = with pkgs; [ coreutils gawk git gnused ];
    text = ''exec bash ${./.}/create-installer.sh "$@"'';
  };
}
