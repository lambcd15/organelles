{ config, lib, pkgs, ... }:

# How a server tells its owner something: root runs `notify SUBJECT < message`, or with --urgent
# to reach the phone as well, over the topic the status page's alerts use. A message waits in the
# spool until it has gone, so one about a network fault is not lost to it.

let
  this-host = config.site.server.host;
  inherit (config.site.mail) relay;
  topic = config.site.apps.gatus.secrets.alert-topic;
  email = if relay == null then null else config.site.notify.email;
  # the relay's account, where only a secret names it
  address = if relay != null && email == null && relay.username == null
    then config.site.apps.mail.secrets.relay-username else null;
  recipient = config.site.secrets.notify-email;
  has-recipient = relay != null && builtins.pathExists recipient.file;
  spool = "/var/spool/notify";
  settings = (pkgs.formats.json { }).generate "notify.json" {
    inherit email spool;
    mail = email != null || address != null;
    host = this-host;
    smtp-port = config.site.apps.mail.ports.submission-local.port;
    ntfy = "https://ntfy.sh";
  };
  notify = pkgs.writeShellScriptBin "notify" ''
    exec ${lib.getExe pkgs.python3} -I ${./notify.py} ${settings} queue "$@"
  '';
in {
  site.apps.mail.ports.submission-local.clients.notify = lib.mkIf (email != null || address != null) [ this-host ];
  site.apps.mail.secrets = lib.mkIf (relay != null && relay.username == null) { relay-username.units.notify = [ this-host ]; };
  site.apps.gatus.secrets.alert-topic.units.notify = [ this-host ];

  environment.systemPackages = [ notify ];
  _module.args.notify = notify;

  systemd.tmpfiles.rules = [ "d ${spool} 0700 root root -" ];

  systemd.paths.notify = {
    description = "Watch for messages to the owner";
    wantedBy = [ "multi-user.target" ];
    pathConfig.PathExistsGlob = "${spool}/*.json";
  };

  systemd.services.notify = {
    description = "Send messages to the owner";
    wants = [ "network-online.target" ];
    after = [ "network-online.target" "mail-relay.service" ];
    environment.SSL_CERT_FILE = "/etc/ssl/certs/ca-certificates.crt";
    # it retries by itself, so the path unit never has to restart it in a hurry
    startLimitIntervalSec = 0;
    sandboxed = true;
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${lib.getExe pkgs.python3} -I ${./notify.py} ${settings} send ${topic.credentials.notify}"
        + lib.optionalString (address != null) " --from-file ${address.credentials.notify}"
        + lib.optionalString has-recipient " --to-file ${recipient.credentials.notify}";
      Restart = "on-failure";
      RestartSec = "5min";
      ReadWritePaths = [ spool ];
    };
  };
}
