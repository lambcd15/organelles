# Loads a site's settings (as a module) and its hosts
conf: rec {
  hosts = conf.hosts or (import (conf + "/hosts.nix"));
  settings.site = conf.site or (import (conf + "/site.nix")) // {
    # their names alone, which need no modules
    hosts = builtins.attrNames (hosts { }).hosts;
  };
}
