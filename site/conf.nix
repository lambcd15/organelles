# The site's own settings, from its conf/
conf: {
  site = import (conf + "/site.nix") // {
    # their names alone, which need no modules
    hosts = builtins.attrNames (import (conf + "/hosts.nix") { }).hosts;
  };
}
