{ config, lib, pkgs, ... }:

# Each shared app as a machine of its own in the tailnet: a tailscaled beside the host's, in
# userspace, passing connections to a Caddy listener that serves that app and no other. The machine
# has the app's usual name, and is shared from the admin console like any other.
#
# The host's tailscaled can only get certificates for its own names, so each machine gets its
# own, which Caddy reads from files.

let
  inherit (config.site) apps dns tailnet;
  inherit (tailnet) nodes redirect-port;
  tailscale = config.services.tailscale.package;
  caddy = config.services.caddy;
  unknown = lib.filter (name: !(apps.${name}.enabled or false)) tailnet.shared-apps;
  unit = name: "tailnet-node-${name}";
  socket = name: "/run/${unit name}/tailscaled.sock";
  cert-dir = "/var/lib/tailnet-certs";
  cert = name: "${cert-dir}/${name}/cert.pem";
  key = name: "${cert-dir}/${name}/key.pem";
  each = f: lib.mkMerge (lib.mapAttrsToList f nodes);
  hardening = {
    CapabilityBoundingSet = "";
    LockPersonality = true;
    NoNewPrivileges = true;
    PrivateDevices = true;
    PrivateTmp = true;
    ProtectControlGroups = true;
    ProtectHome = true;
    ProtectKernelModules = true;
    ProtectKernelTunables = true;
    ProtectSystem = "strict";
    RestrictSUIDSGID = true;
  };
  publish = name: node: pkgs.writeShellApplication {
    name = "${unit name}-publish";
    runtimeInputs = [ tailscale pkgs.jq pkgs.coreutils pkgs.diffutils ];
    text = ''
      ts() { tailscale --socket=${socket name} "$@"; }
      state() { ts status --json 2>/dev/null | jq -r "$1" || true; }

      if [ "$(state .BackendState)" != Running ]; then
        echo "Waiting for this machine to join the tailnet; run: sudo tailnet-login"
        until [ "$(state .BackendState)" = Running ]; do sleep 10; done
      fi
      ts serve reset
      ts serve --bg --tcp=80 tcp://127.0.0.1:${toString redirect-port}
      ts serve --bg --tcp=443 tcp://127.0.0.1:${toString node.port}

      # Tailscale renews a certificate when asked for one too near its end
      cd ${cert-dir}/${name}
      while true; do
        have=$(state '.Self.DNSName | rtrimstr(".")')
        if [ "$have" != ${node.domain} ]; then
          echo "<4>The tailnet calls this machine $have, not ${node.domain}: delete the Service or machine holding that name, then rename this one"
          sleep 60
        elif ts cert --min-validity=720h --cert-file=cert.new --key-file=key.new ${node.domain}; then
          chmod 640 cert.new key.new
          if cmp -s cert.new cert.pem; then
            rm cert.new key.new
          else
            mv key.new key.pem
            mv cert.new cert.pem
          fi
          sleep 1d
        else
          sleep 5m
        fi
      done
    '';
  };
  login = pkgs.writeShellApplication {
    name = "tailnet-login";
    runtimeInputs = [ tailscale pkgs.jq ];
    text = ''
      [ "$(id -u)" = 0 ] || { echo "Run this with sudo" >&2; exit 1; }
    '' + lib.concatStrings (lib.mapAttrsToList (name: _: ''
      if [ "$(tailscale --socket=${socket name} status --json | jq -r .BackendState)" = Running ]; then
        echo "${name}: already in the tailnet"
      else
        echo "${name}: open the link below and sign in"
        tailscale --socket=${socket name} up --hostname=${name} --accept-dns=false
      fi
    '') nodes);
  };
in {
  config = lib.mkIf (dns.provider == "tailscale" && nodes != { }) {
    assertions = [ {
      assertion = unknown == [ ];
      message = "site.tailnet.shared-apps names ${toString unknown}, which this site does not run";
    } ];

    environment.systemPackages = [ login ];

    users.users = lib.mapAttrs' (_: node: lib.nameValuePair node.user {
      isSystemUser = true;
      group = node.user;
    }) nodes;
    users.groups = lib.mapAttrs' (_: node: lib.nameValuePair node.user { }) nodes;

    systemd.services = lib.mkMerge [
      (each (name: node: {
        ${unit name} = {
          description = "The tailnet machine ${name}";
          wantedBy = [ "multi-user.target" ];
          wants = [ "network-online.target" ];
          # its firewall first: until then it could reach every local port
          requires = [ "nftables.service" ];
          after = [ "network-online.target" "nftables.service" ];
          serviceConfig = hardening // {
            Type = "notify";
            ExecStart = "${tailscale}/bin/tailscaled --tun=userspace-networking --port=0 "
              + "--statedir=/var/lib/tailnet-nodes/${name} --socket=${socket name}";
            User = node.user;
            Group = node.user;
            StateDirectory = "tailnet-nodes/${name}";
            StateDirectoryMode = "0700";
            RuntimeDirectory = unit name;
            RuntimeDirectoryMode = "0700";
            Restart = "on-failure";
            RestartSec = 5;
          };
        };
        "${unit name}-publish" = {
          description = "Serve and certify the tailnet machine ${name}";
          wantedBy = [ "multi-user.target" ];
          requires = [ "tailnet-certs.service" ];
          bindsTo = [ "${unit name}.service" ];
          after = [ "${unit name}.service" "tailnet-certs.service" ];
          serviceConfig = hardening // {
            ExecStart = lib.getExe (publish name node);
            User = node.user;
            Group = node.user;
            ReadWritePaths = [ "${cert-dir}/${name}" ];
            Restart = "on-failure";
            RestartSec = 30;
          };
        };
      }))
      {
        # Caddy starts only with every certificate there, so each has a stand-in until its machine joins
        tailnet-certs = {
          description = "Make places for the tailnet machines' certificates";
          requiredBy = [ "caddy.service" ];
          before = [ "caddy.service" ];
          path = [ pkgs.openssl ];
          script = lib.concatStrings (lib.mapAttrsToList (name: node: ''
            install -d -m 2750 -o ${node.user} -g ${caddy.group} ${cert-dir}/${name}
            if [ ! -s ${cert name} ] || [ ! -s ${key name} ]; then
              openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
                -subj "/CN=${node.domain}" -addext "subjectAltName=DNS:${node.domain}" \
                -keyout ${key name} -out ${cert name}
              chown ${node.user}:${caddy.group} ${cert name} ${key name}
              chmod 640 ${cert name} ${key name}
            fi
          '') nodes);
          serviceConfig = { Type = "oneshot"; RemainAfterExit = true; };
        };
        tailnet-certs-reload = {
          description = "Give Caddy the tailnet machines' new certificates";
          serviceConfig = {
            Type = "oneshot";
            ExecStart = "${config.systemd.package}/bin/systemctl try-reload-or-restart caddy.service";
          };
        };
      }
    ];
    systemd.paths.tailnet-certs-reload = {
      wantedBy = [ "multi-user.target" ];
      after = [ "tailnet-certs.service" ];
      pathConfig.PathChanged = map cert (lib.attrNames nodes);
    };

    # In userspace, tailscaled passes a connection to any port it does not serve on to that port of
    # this host, where every app listens. So each may reach only its own app, and the resolver.
    networking.nftables = {
      tables.tailnet-nodes = {
        family = "inet";
        content = ''
          chain output {
            type filter hook output priority filter - 1; policy accept;
            ${lib.concatStrings (lib.mapAttrsToList (_: node: ''
              ct state new meta skuid "${node.user}" fib daddr type local tcp dport != { 53, ${toString redirect-port}, ${toString node.port} } reject with tcp reset
              ct state new meta skuid "${node.user}" oifname "lo" ip daddr 127.0.0.0/8 udp dport != 53 reject
              ct state new meta skuid "${node.user}" oifname "lo" ip6 daddr ::1 udp dport != 53 reject
            '') nodes)}
          }
        '';
      };
      # The build has no such users to check the rules with
      preCheckRuleset = ''
        sed -i 's/skuid "ts-[^"]*"/skuid "root"/' ruleset.conf
      '';
    };

    services.caddy.virtualHosts = each (name: node: let usual = caddy.virtualHosts.${node.domain}; in {
      # Apps on this host come here, by the names in its hosts file
      ${node.domain}.extraConfig = lib.mkBefore "tls ${cert name} ${key name}\n";
      "http://${node.domain}:${toString redirect-port}" = {
        listenAddresses = [ "127.0.0.1" ];
        inherit (usual) logFormat;
        extraConfig = "redir https://${node.domain}{uri} permanent";
      };
      "https://${node.domain}:${toString node.port}" = {
        listenAddresses = [ "127.0.0.1" ];
        inherit (usual) logFormat;
        # No Alt-Svc: it would offer HTTP/3 at this port, which the machine does not pass on
        extraConfig = ''
          header -Alt-Svc
          ${usual.extraConfig}
        '';
      };
    });
  };
}
