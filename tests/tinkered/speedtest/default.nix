{ config, lib, pkgs, ... }:

let
  app = config.site.apps.speedtest;
in {
  site.apps.speedtest.enabled = true;
  systemd.services.${app.service} = {
    description = "The site's own speed test";
    wantedBy = [ "multi-user.target" ];
    sandboxed = true;
    serviceConfig = {
      ExecStart = "${lib.getExe pkgs.python3Minimal} -m http.server ${toString app.port}";
      DynamicUser = true;
    };
  };
  services.caddy.virtualHosts.${app.domain}.extraConfig = "import auth";
}
