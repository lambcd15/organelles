{ lib, site-lib, ... }:

{
  options.site.apps.grafana = site-lib.mkAppOption {
    health.path = "/api/health";
    name = "Grafana";
    homepage = "https://grafana.com/oss/grafana";
    description = "what the servers are doing, and were";
    simpleicon = "grafana";
    service = "grafana";
    # every page is declared, and the readings are kept by victoriametrics
    usesStateDir = false;
    subdomain = "systems";
    port = 3300;
    ports = {
      readings = { port = 8428; unit = "victoriametrics"; clients = [ "grafana" ]; };
      node-exporter = { port = 9100; unit = "prometheus-node-exporter"; clients = [ "victoriametrics" ]; };
    };
    admin = null;
    extra-groups = [ "admin" ];
    auth.access = { };
  };

  options.site.monitoring = {
    others = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = { r720 = "192.0.2.10:9100"; };
      description = ''
        Machines outside the site to show beside its own, by name: where each one's
        node_exporter answers, with machine_metrics.py's readings among its own.
      '';
    };
    keep = lib.mkOption {
      type = lib.types.str;
      default = "3y";
      description = "How long readings are kept";
    };
  };
}
