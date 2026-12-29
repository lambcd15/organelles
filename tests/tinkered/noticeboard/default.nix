{ config, lib, pkgs, ... }:

let
  app = config.site.apps.noticeboard;
in {
  site.apps.noticeboard.enabled = true;
  systemd.services.noticeboard = {
    wantedBy = [ "multi-user.target" ];
    sandboxed = true;
    serviceConfig = {
      ExecStart = "${lib.getExe pkgs.python3Minimal} -m http.server ${toString app.port}";
      DynamicUser = true;
      StateDirectory = "noticeboard";
      WorkingDirectory = "/var/lib/noticeboard";
    };
  };
  services.caddy.virtualHosts.${app.domain}.extraConfig = "import auth";
}
