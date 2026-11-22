{ config, lib, pkgs, ... }:

let
  # mus.local is short so its QR code (HTTP://MUS.LOCAL) is 21x21 at ECC Q.
  mdns-alias = "mus.local";
  lyrion-domains = [ "music.lan" mdns-alias ];
  music-dir = "/data/media/music";
  inherit (config.site) ports;
  # GCC 16 vectorises Image::Scale's cos() into libmvec calls, but the module
  # links without -lm, so it fails to load with an undefined _ZGVbN2v_cos.
  perlPackages = pkgs.perlPackages.overrideScope (_: super: {
    ImageScale = super.ImageScale.overrideAttrs { NIX_LDFLAGS = "-lm"; };
  });
  # Upstream PR pending; drop the patch (or the plugin) once it is released.
  deezer-plugin = pkgs.applyPatches {
    name = "lms-deezer-3.3.0";
    src = pkgs.fetchFromGitHub {
      owner = "philippe44";
      repo = "lms-deezer";
      rev = "3.3.0";
      hash = "sha256-TXX15KMucUibrcN7p3KPT09ZZvhuE3UBUBxdjMvdeVQ=";
    };
    patches = [ ./deezer-global-search.patch ];
  };
  patched-slimserver = (pkgs.slimserver.override { inherit perlPackages; }).overrideAttrs (old: {
    postPatch = (old.postPatch or "") + ''
      # Temporary workaround for SQLite/FTS corruption.
      rm -rf Slim/Plugin/FullTextSearch
      # Manifests are only scanned under Slim/Plugin, but the module is
      # Plugins::Deezer::*, which resolves through $Bin on @INC.
      cp -r ${deezer-plugin} Slim/Plugin/Deezer
      chmod -R u+w Slim/Plugin/Deezer
      mkdir -p Plugins
      ln -s ../Slim/Plugin/Deezer Plugins/Deezer
    '';
  });
in {
  services.slimserver = {
    enable = true;
    package = patched-slimserver;
  };

  systemd.services.slimserver = {
    path = [ pkgs.yt-dlp pkgs.deno ];
    serviceConfig = {
      # players reach slimproto on 3483 regardless, so only these two are settable
      ExecStart = lib.mkForce (lib.escapeShellArgs [
        (lib.getExe patched-slimserver)
        "--logdir" "${config.services.slimserver.dataDir}/logs"
        "--prefsdir" "${config.services.slimserver.dataDir}/prefs"
        "--cachedir" "${config.services.slimserver.dataDir}/cache"
        "--noimage" "--novideo"
        "--httpport" (toString ports.lyrion-web.port)
        "--cliport" (toString ports.lyrion-cli.port)
      ]);
      NoNewPrivileges = true;
      LockPersonality = true;
      ProtectSystem = "strict";
      ProtectHome = true;
      PrivateTmp = true;
      PrivateUsers = true;
      PrivateDevices = true;
      ProtectKernelTunables = true;
      ProtectKernelModules = true;
      ProtectKernelLogs = true;
      ProtectControlGroups = true;
      ProtectHostname = true;
      ProtectClock = true;
      ProtectProc = "invisible";
      ProcSubset = "pid";
      RemoveIPC = true;
      RestrictRealtime = true;
      RestrictNamespaces = true;
      RestrictSUIDSGID = true;
      MemoryDenyWriteExecute = true;
      StateDirectory = "slimserver";
      ReadOnlyPaths = [ music-dir "/nix" ];
      ReadWritePaths = [ "/var/lib/slimserver" ];
      UMask = "0077";
      DevicePolicy = "closed";
      SystemCallArchitectures = "native";
      SystemCallFilter = [
        " " # This is needed to clear the SystemCallFilter existing definitions
        "~@reboot"
        "~@swap"
        "~@obsolete"
        "~@mount"
        "~@module"
        "~@debug"
        "~@cpu-emulation"
        "~@clock"
        "~@raw-io"
        "~@privileged"
      ];
      CapabilityBoundingSet = [ " " "CAP_NET_BROADCAST" ];
    };
  };

  # resolved can only publish the host's own name, so Avahi takes over mDNS
  # here; the global off overrides any link's MulticastDNS, and two
  # responders would contest the host name.
  services.resolved.settings.Resolve.MulticastDNS = false;
  services.avahi = {
    enable = true;
    nssmdns4 = true;
    settings.publish = {
      disable-publishing = false;
      publish-addresses = true;
      # Otherwise Avahi refuses avahi-publish's records ("Not permitted").
      disable-user-service-publishing = false;
    };
  };
  site.ports.mdns.unit = "avahi-daemon";

  # The address is read at start, so a DHCP change needs a restart to follow.
  systemd.services.lyrion-mdns-alias = {
    description = "Publish ${mdns-alias} over mDNS";
    after = [ "avahi-daemon.service" "network-online.target" ];
    wants = [ "network-online.target" ];
    bindsTo = [ "avahi-daemon.service" ];
    wantedBy = [ "multi-user.target" ];
    script = ''
      address=$(${pkgs.iproute2}/bin/ip -4 -o route get 1.1.1.1 | ${pkgs.gnused}/bin/sed -n 's/.* src \([^ ]*\).*/\1/p')
      if [ -z "$address" ]; then
        echo "no IPv4 source address for the default route; cannot publish ${mdns-alias}" >&2
        exit 1
      fi
      exec ${pkgs.avahi}/bin/avahi-publish --address --no-reverse ${mdns-alias} "$address"
    '';
    serviceConfig = {
      DynamicUser = true;
      # avahi-publish exits 0 even when the daemon refuses its records.
      Restart = "always";
      RestartSec = 10;
      ProtectSystem = "strict";
      ProtectHome = true;
      PrivateTmp = true;
      NoNewPrivileges = true;
    };
  };

  services.caddy.virtualHosts = lib.mkMerge (map (domain: {
    "http://${domain}".extraConfig =
      ''
      handle /html/images/icon* {
          uri strip_prefix /html/images/
          root ${config.site.assets}/lyrion
          file_server
      }
      reverse_proxy :${toString ports.lyrion-web.port}
      '';
  }) lyrion-domains);
}
