# Runs every app at once, to catch any that no longer start after an update
{ sites, lib, ... }:

let
  # Excluded, as they need large downloads to start
  left-out = [
    "crowdsec" # rules
    "llm" # models
  ];
  everything = sites.all-but left-out;
in {
  large = true;
  memory = 9216;
  sites.everything = sites.site (everything.conf // {
    hosts = by-name: lib.recursiveUpdate (everything.conf.hosts by-name) {
      common = [ { services.immich.settings.machineLearning.clip.enabled = lib.mkForce false; } ];
    };
  });
  script = ''
    # Fava starts once its ledger has been synced
    deploy("everything", down=["Services on alpha: Fava"])
    alpha.succeed("install -D -o syncthing -g syncthing /dev/null /var/lib/syncthing/tec-ledger/finance.beancount")
    healthy()
    reboot()
  '';
}
