{ inputs, mkSite }:

let
  inherit (inputs.nixpkgs) lib;
  pkgs = inputs.nixpkgs.legacyPackages.x86_64-linux;
  sites = import ./sites.nix { inherit lib mkSite; };
  refusals = import ./refusals.nix { inherit lib sites; };
  story = import ./story.nix { inherit lib pkgs; };
  written-stories = lib.mapAttrs' (file: _: lib.nameValuePair (lib.removeSuffix ".nix" file) (import (./stories + "/${file}") { inherit lib pkgs sites; }))
    (lib.filterAttrs (_: type: type == "regular") (builtins.readDir ./stories));
  breakages = import ./breakages.nix { inherit lib sites; };
in rec {
  inherit sites;
  evaluate = import ./evaluate.nix { inherit lib pkgs refusals; };
  jobs = {
    inherit (import ./evaluation.nix { inherit lib pkgs sites breakages; }) sites catches;
    comparisons = import ./comparisons.nix { inherit lib pkgs sites; };
    addressing = import ./addressing.nix { inherit lib pkgs; };
    refusals = lib.mapAttrs (_: refusal: refusal.system) refusals;
  };
  stories = lib.mapAttrs (name: written: story ({ inherit name; } // written)) written-stories
    // { installer = import ./installer { inherit pkgs inputs mkSite; }; };
  # Creates the workflow's matrix. The hash changes when anything a story depends on changes
  choose = pkgs.writeShellApplication {
    name = "choose";
    runtimeInputs = [ pkgs.jq ];
    text = ''
      stories=${lib.escapeShellArg (builtins.toJSON (lib.mapAttrsToList (name: story: { inherit name; large = story.large or false; every-push = story.every-push or false; }) (written-stories // { installer = { }; })))}
      jq -c --arg wanted "$*" '($wanted | split(" ")) as $names | if ($names - ["all", "every-push"] - map(.name)) != [] then error("no such story: \($names - map(.name))") else .[] end | select($wanted == "all" or (."every-push" and $wanted == "every-push") or (.name | IN($names[])))' <<<"$stories" |
        while read -r story; do
          drv=$(nix eval --raw ".#tests.stories.$(jq -r .name <<<"$story").drvPath")
          jq -c --arg hash "$(basename "$drv" | cut -c-32)" '{ name, large, $hash }' <<<"$story"
        done | jq -cs . | sed 's/^/stories=/'
    '';
  };
  # Run after pushing a release
  mark-release = pkgs.writeShellScriptBin "mark-release" "${lib.getExe pkgs.git} rev-parse HEAD > tests/previous-release";
  # Evaluated in separate processes, as a hosted runner lacks the memory to do it in one
  build = pkgs.writeShellApplication {
    name = "build";
    runtimeInputs = [ pkgs.nix-eval-jobs pkgs.jq ];
    text = ''
      jobs=$(nix-eval-jobs --workers "''${WORKERS:-4}" --max-memory-size 2500 --force-recurse --flake .#tests.to-build)
      jq -r 'select(.error) | "\u2717 \(.attr)\n\(.error)\n"' <<<"$jobs" >&2
      jq -r '.drvPath // empty | . + "^*"' <<<"$jobs" | nix build --no-link --print-build-logs --keep-going --stdin
      jq -es 'length > 0 and all(.error == null)' <<<"$jobs" >/dev/null
    '';
  };
  to-build = { inherit builds scripts; };
  builds = import ./builds.nix { inherit lib pkgs sites; };
  scripts = import ./scripts.nix { inherit lib pkgs mkSite; };
  sources = import ./sources.nix { inherit lib pkgs sites; };
  make-secrets = pkgs.writeShellApplication {
    name = "make-secrets";
    runtimeInputs = [ pkgs.git ];
    # Runs in a temporary repository. The value typed at each prompt looks like a Cloudflare token, as Caddy
    # checks the format
    text = ''
      root=$(mktemp -d)
      trap 'rm -rf "$root"' EXIT
      git -C "$root" init -q
      cp -r tests/secrets "$root/secrets"
      install -Dm 600 tests/key "$root/.ssh/id_ed25519"
      cp tests/key.pub "$root/.ssh/id_ed25519.pub"
      ${lib.concatMapStrings (site: ''
        (cd "$root" && yes tests-only-tests-only-tests-only-tests | HOME=$root ${site.apps.x86_64-linux.secrets.program}) || [ $? = 141 ]
      '') ([ sites.everything ] ++ lib.attrValues sites.shapes)}
      # This has to come from Headscale, so a made-up value does not work
      rm "$root/secrets/credentials/tailscale-preauth.age"
      cp -r "$root/secrets/." tests/secrets/
    '';
  };
}
