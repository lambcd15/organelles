#!/usr/bin/env bash
self=$(realpath "$0")
if [ -z "$CONF_REPO_URL" ]; then
  repo_url=$(
    git remote get-url origin |
    sed -E '
      /^https?:\/\//b                    # already OK → branch to end
      s#^ssh://([^@/]+@)?([^/:]+)(:[0-9]+)?/#https://\2/#
      s#^([^@/]+@)?([^/:]+):([^/].*)$#https://\2/\3#
    '
  )
  export CONF_REPO_URL="$repo_url"
fi
pushd $(mktemp -d) >/dev/null || exit 1
awk '/^#--flake\.nix--#/ {found = 1; next} found' "$self" > flake.nix
cp "$(dirname "$self")/installer-image.nix" .
nix build --impure '.#nixosConfigurations.systemInstallerIso.config.system.build.isoImage'
outiso="$(realpath result/iso/*.iso)"
popd >/dev/null
ln -sf "$outiso" "${1:-./nixos-installer.iso}"
exit 0

#--flake.nix--#

{
  description = "Custom NixOS install media";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
  outputs = { self, nixpkgs }: {
    nixosConfigurations = {
      systemInstallerIso = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          # These are why we need `--impure`.
          (import ./installer-image.nix {
            repo-url = builtins.getEnv "CONF_REPO_URL";
            key-file = builtins.path {
              path = "${builtins.getEnv "HOME"}/.ssh/id_ed25519.pub";
              name = "host-root-pubkey";
            };
          })
        ];
      };
    };
  };
}
