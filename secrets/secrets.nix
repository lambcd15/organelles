# agenix's rules, for running it here by itself; `nix run .#secrets` has its own from the same place
let inherit (import ../site/manifest.nix) site site-lib; in site-lib.agenix-rules site
