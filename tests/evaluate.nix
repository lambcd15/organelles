# Every job must succeed, except refusals, which must fail with the expected message
{ lib, pkgs, refusals }:

pkgs.writeShellApplication {
  name = "evaluate";
  runtimeInputs = [ pkgs.nix-eval-jobs pkgs.jq ];
  text = ''
    log=$(mktemp)
    trap 'rm -f "$log"' EXIT
    # evaluating a site takes up to 2 GB
    workers=''${WORKERS:-4}
    results=$(nix-eval-jobs --workers "$workers" --max-memory-size 2500 --force-recurse --flake "''${1:-.}#tests.jobs" 2>"$log" |
      jq -c '{ job: .attr, error: (.error // null | if . then gsub("\u001b\\[[0-9;]*m"; "") else . end) }')
    [ -n "$results" ] || { cat "$log" >&2; exit 1; }
    checked=$(jq -c --argjson refusals ${lib.escapeShellArg (builtins.toJSON (lib.mapAttrs (_: refusal: refusal.message) refusals))} '
      def last_error: split("\n") | (map(test("error:")) | rindex(true) // 0) as $at | .[$at:] | join("\n");
      (.job | split(".")) as [$group, $name] | . + { problem: (
        if $group != "refusals" then (if .error then (.error | last_error) else null end)
        elif .error == null then "evaluated, but should have failed with: \($refusals[$name])"
        elif .error | contains($refusals[$name]) then null
        else "should have failed with: \($refusals[$name])\nbut failed with:\n\(.error | last_error)" end) }
    ' <<<"$results")
    jq -rs '(.[] | select(.problem) | "\u2717 \(.job)\n\(.problem)\n"),
        "\(map(select(.problem == null)) | length) of \(length) passed"
    ' <<<"$checked"
    jq -es 'length > 0 and all(.problem == null)' <<<"$checked" >/dev/null
  '';
}
