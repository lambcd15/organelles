# The scripts in secrets/scripts, with a site's secrets and the tools they need: `nix run .#secrets`
{ pkgs, agenix, site, site-lib }:

let
  inherit (pkgs) lib;
  rules = site-lib.agenix-rules site;
  declared = lib.mapAttrs (path: secret: {
    inherit (secret) description;
    recipients = rules.${path}.publicKeys;
    generate = if secret.kind == "key" then secret.generate else null;
    used = lib.elem path site.secrets-in-use;
  }) site.secret-files;
in pkgs.writeShellApplication {
  name = "secrets";
  meta.description = "Make and edit the site's secrets";
  runtimeInputs = with pkgs; [ agenix authelia bash coreutils gawk git gnugrep gnused jq openssl wireguard-tools ];
  runtimeEnv = {
    SITE_SECRETS = pkgs.writeText "secrets.json" (builtins.toJSON declared);
    SITE_RULES = pkgs.writeText "agenix-rules.nix" "builtins.fromJSON ''${builtins.toJSON rules}''";
    SITE_RECIPIENTS = "${site-lib.secrets-dir + "/recipients.nix"}";
  };
  text = ''exec bash ${../secrets/scripts}/make.sh "$@"'';
}
