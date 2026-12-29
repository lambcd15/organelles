{ config, lib, pkgs, ... }:

# Some services exit if they cannot fetch Authelia's OIDC discovery document, for example before a new
# site has a certificate. These are skipped until Authelia responds, then started.

let
  inherit (config.services.authelia-online) units;
  answers = "${lib.getExe pkgs.curl} -sf -o /dev/null --max-time 5 ${config.site.apps.authelia.url}/.well-known/openid-configuration";
  service = description: {
    inherit description;
    wants = [ "network-online.target" ];
    after = [ "network-online.target" ];
    startLimitIntervalSec = 0;
  };
in {
  options.services.authelia-online.units = lib.mkOption {
    type = lib.types.listOf lib.types.str;
    default = [ ];
    description = "Services that only start once Authelia's OIDC discovery document is available";
  };

  config.systemd.services = lib.mkIf (units != [ ]) (lib.genAttrs units (_: {
    wants = [ "authelia-online.service" ];
    after = [ "authelia-online.service" ];
    serviceConfig.ExecCondition = "+${pkgs.writeShellScript "authelia-answers" ''
      ${answers} && exit
      echo "Authelia is not responding; this service will start when it does"
      ${config.systemd.package}/bin/systemctl start --no-block authelia-awaited
      exit 1
    ''}";
  }) // {
    # No RemainAfterExit, so that it runs again for each unit that wants it
    authelia-online = service "Wait briefly for Authelia's OIDC discovery document" // {
      script = ''
        until ${answers} || [ $SECONDS -gt 45 ]; do sleep 2; done
      '';
      serviceConfig.Type = "oneshot";
    };
    authelia-awaited = service "Start skipped services once Authelia responds" // {
      script = ''
        until ${answers}; do sleep 5; done
        for unit in ${lib.escapeShellArgs (map (unit: "${unit}.service") units)}; do
          [ "$(systemctl show -P Result "$unit")" != exec-condition ] || systemctl start --no-block "$unit"
        done
      '';
      serviceConfig.Type = "exec";
    };
  });
}
