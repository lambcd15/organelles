#!/usr/bin/env bash
# Short for `nix run .#secrets --`, which gives the scripts this site's secrets and their tools
set -euo pipefail
cd "$(dirname "$(realpath "$0")")"
exec nix --extra-experimental-features 'nix-command flakes' run --accept-flake-config ..#secrets -- "$@"
