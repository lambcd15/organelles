# Finds what a machine needs to build a site offline when its secrets and revision are only known during
# the test. Compares two evaluations that differ only in these, and collects the inputs of every
# derivation that changes. This builds during evaluation.
{ pkgs }:

roots: other-roots:

let
  inherit (pkgs) lib;
  # Without string context, which would build every derivation
  drv-files = lib.concatMap (root: map (drv: builtins.appendContext drv { ${drv}.path = true; })
    (lib.attrNames (builtins.getContext "${root}")));
  needed = pkgs.runCommandLocal "needed-to-build.json" { nativeBuildInputs = [ pkgs.python3 ]; } ''
    python3 ${./offline.py} ${toString (drv-files roots)} -- ${toString (drv-files other-roots)} > $out
  '';
in lib.mapAttrsToList
  (path: { drv, output }: builtins.appendContext path { ${drv}.outputs = [ output ]; })
  (builtins.fromJSON (builtins.unsafeDiscardStringContext (builtins.readFile needed)))
