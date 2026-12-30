{ config, lib, pkgs, ... }:

# One page for what every server is doing, live and over time. Each machine is asked for its
# readings, so one that is off simply doesn't answer: its history stays, and nothing wakes it.
# machine_metrics.py takes those node_exporter lacks; other machines run the same file.

let
  app = config.site.apps.grafana;
  this-host = config.site.server.host;
  inherit (config.site) monitoring;
  exporter = config.services.prometheus.exporters.node;
  readings-dir = "/run/machine-metrics";
  machines = [ this-host ] ++ lib.attrNames monitoring.others;
  secret-key = "/var/lib/grafana/secret-key";
  dashboard = (pkgs.formats.json { }).generate "servers.json" (import ./dashboard.nix { inherit lib machines; });
in {
  site.apps.grafana.enabled = true;

  services.grafana = {
    enable = true;
    # no longer part of Grafana itself
    declarativePlugins = [ pkgs.grafanaPlugins.prometheus ];
    settings = {
      server = {
        http_addr = "127.0.0.1";
        http_port = app.port;
        inherit (app) domain;
        root_url = app.url;
      };
      # Authelia decides who gets in; there is nothing to sign in to beyond it, or to change
      "auth.anonymous" = { enabled = true; org_role = "Viewer"; };
      auth.disable_login_form = true;
      "auth.basic".enabled = false;
      security = {
        disable_initial_admin_creation = true;
        secret_key = "$__file{${secret-key}}";
      };
      dashboards.default_home_dashboard_path = "${dashboard}";
      analytics = { reporting_enabled = false; check_for_updates = false; check_for_plugin_updates = false; feedback_links_enabled = false; };
      news.news_feed_enabled = false;
      plugins.preinstall_disabled = true;
    };
    provision = {
      enable = true;
      datasources.settings = {
        # those since removed from here go too
        prune = true;
        datasources = [ {
          name = "Readings";
          uid = "readings";
          type = "prometheus";
          url = "http://127.0.0.1:${toString app.ports.readings.port}";
          isDefault = true;
          jsonData = { timeInterval = "30s"; httpMethod = "POST"; };
        } ];
      };
      dashboards.settings.providers = [ {
        name = "servers";
        options.path = pkgs.linkFarm "dashboards" { "servers.json" = dashboard; };
      } ];
    };
  };

  systemd.services.grafana.preStart = lib.mkBefore ''
    [ -s ${secret-key} ] || (umask 077; ${lib.getExe pkgs.openssl} rand -hex 32 > ${secret-key})
  '';

  services.victoriametrics = {
    enable = true;
    listenAddress = "127.0.0.1:${toString app.ports.readings.port}";
    retentionPeriod = monitoring.keep;
    extraOptions = [ "-loggerLevel=WARN" ];
    prometheusConfig = {
      global.scrape_interval = "30s";
      scrape_configs = [ {
        job_name = "machines";
        scrape_timeout = "10s";
        static_configs = lib.mapAttrsToList (machine: address: {
          targets = [ address ];
          labels = { inherit machine; };
        }) ({ ${this-host} = "127.0.0.1:${toString exporter.port}"; } // monitoring.others);
      } ];
    };
  };
  # A fixed user, so data-mounts can give it a directory on /data
  systemd.services.victoriametrics.serviceConfig = {
    DynamicUser = lib.mkForce false;
    User = "victoriametrics";
    Group = "victoriametrics";
  };
  users.users.victoriametrics = { isSystemUser = true; group = "victoriametrics"; };
  users.groups.victoriametrics = { };

  services.prometheus.exporters.node = {
    enable = true;
    listenAddress = "127.0.0.1";
    port = app.ports.node-exporter.port;
    extraFlags = [ "--collector.textfile.directory=${readings-dir}" ];
  };

  systemd.services.machine-metrics = {
    description = "Take this server's readings";
    path = [ pkgs.iproute2 ];
    sandboxed = true;
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${lib.getExe pkgs.python3} -I ${./machine_metrics.py} ${readings-dir}/machine.prom "
        + lib.escapeShellArgs ([ "/=System" ] ++ lib.optional (config.fileSystems ? "/data") "/data=Data");
      StateDirectory = "machine-metrics";
      RuntimeDirectory = "machine-metrics";
      RuntimeDirectoryMode = "0755";
      RuntimeDirectoryPreserve = true;
      # it reads every process, and the processor's energy counter, which only root may
      ProtectProc = "default";
      CapabilityBoundingSet = [ "CAP_DAC_READ_SEARCH" "CAP_SYS_PTRACE" ];
      RestrictAddressFamilies = [ "AF_UNIX" "AF_NETLINK" ];
      Nice = 10;
    };
  };
  systemd.timers.machine-metrics = {
    wantedBy = [ "timers.target" ];
    timerConfig = { OnBootSec = "30s"; OnUnitActiveSec = "1min"; AccuracySec = "5s"; };
  };

  services.caddy.virtualHosts.${app.domain}.extraConfig = "import auth";
}
