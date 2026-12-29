# Downloads every pinned source again, to find any that have moved or changed
{ lib, pkgs, sites }:

let
  roots = map (site: site.nixosConfigurations.alpha.config.system.build.etc) [
    sites.everything
    sites.shapes.lone-bunny-hosted
    sites.shapes.lone-tailnet-relayed
  ] ++ [ (pkgs.callPackage ../apps/mail/packages/s3-overflow.nix { }) ];
in pkgs.writeShellApplication {
  name = "sources";
  runtimeInputs = with pkgs; [ findutils gawk gnugrep jq nixVersions.latest ];
  runtimeEnv.NIX_CONFIG = "extra-experimental-features = nix-command";
  text = ''
    pins=$(grep -rhoE 'sha256-[A-Za-z0-9+/]{43}=' ${../apps} ${../modules} | sort -u)
    # For each pinned derivation: its hash, whether it is a source, and its name
    pinned=$(nix derivation show --recursive ${toString (map (root: builtins.unsafeDiscardOutputDependency root.drvPath) roots)} |
      jq -r '.derivations | to_entries[] | (.value.env + .value.structuredAttrs) as $env | select($env.outputHash)
        | [$env.outputHash, ($env | has("url") or has("urls")) or (.value.name | startswith("caddy-src")), .key] | @tsv' |
      grep -F "$pins")
    unused=$(grep -vxFf <(cut -f 1 <<< "$pinned") <<< "$pins" || true)
    [ -z "$unused" ] || { printf 'No test site uses these hashes:\n%s\n' "$unused" >&2; exit 1; }
    # dependency bundles are excluded, as they are large
    mapfile -t sources < <(awk '$2 == "true" { print "/nix/store/" $3 "^out" }' <<< "$pinned")
    nix build --no-link --keep-going "''${sources[@]}"
    # run separately, as a mismatch in a batch makes Nix 2.29 hang
    printf '%s\n' "''${sources[@]}" | xargs -P 8 -n 1 nix build --no-link --rebuild
    echo "Fetched ''${#sources[@]} sources, all unchanged"
  '';
}
