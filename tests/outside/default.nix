# Simulates the internet for the machines under test, and accepts connections to any address. Caddy handles
# HTTPS and is the ACME server; outside.py does everything else. The keys here are only used in tests.
{ lib, pkgs, ... }:

let
  python = pkgs.python3.withPackages (packages: with packages; [ aiosmtpd cryptography dnspython ]);
  certificate = pkgs.runCommand "outside-certificate" { nativeBuildInputs = [ pkgs.openssl ]; } ''
    mkdir $out
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc -keyout $out/key.pem -out request -subj /CN=outside
    openssl x509 -req -in request -CA ${./ca.crt} -CAkey ${./ca.key} -days 36500 -out $out/cert.pem \
      -extfile <(echo subjectAltName=DNS:cloudflare-dns.com,DNS:dns.quad9.net,DNS:smtp.example.net)
  '';
in {
  networking = {
    useDHCP = false;
    useNetworkd = true;
    firewall.enable = false;
    nameservers = [ "127.0.0.1" ];
    interfaces.eth1 = {
      ipv4.addresses = lib.mkForce [ { address = "11.0.0.10"; prefixLength = 24; } ];
      ipv6.addresses = lib.mkForce [ { address = "2a11::10"; prefixLength = 64; } ];
    };
  };
  services.resolved.enable = false;
  # Accept every address. The routes back to the machines must also be in the local table, as Linux checks
  # it first.
  systemd.network.networks = {
    "10-everywhere" = {
      matchConfig.Name = "lo";
      routes = map (Destination: { inherit Destination; Type = "local"; Table = "local"; }) [ "0.0.0.0/0" "::/0" ];
    };
    "40-eth1".routes = map (Destination: { inherit Destination; Scope = "link"; Table = "local"; }) [ "11.0.0.0/24" "2a11::/64" "fe80::/64" ];
  };
  # Needed to send UDP replies from any address
  boot.kernel.sysctl = { "net.ipv4.ip_nonlocal_bind" = 1; "net.ipv6.ip_nonlocal_bind" = 1; };

  # One minute slow, so that new certificates are already valid on every machine
  boot.postBootCommands = "${pkgs.coreutils}/bin/date -s '1 minute ago'";
  # This driver would correct the clock
  boot.blacklistedKernelModules = [ "rtc_cmos" ];
  services.timesyncd.enable = false;

  security.pki.certificateFiles = [ ./ca.crt ];
  environment.systemPackages = with pkgs; [ curl nftables ];

  systemd.services.outside = {
    wantedBy = [ "multi-user.target" ];
    before = [ "caddy.service" ];
    path = [ pkgs.iputils ];
    environment = {
      DNS_ROOT_KEY = ./dns-root.pem;
      SPAM_FILTER_RULES = "${pkgs.stalwart_1.spam-filter}/spam-filter-rules.json.gz";
      TLS_CERTIFICATE = "${certificate}/cert.pem";
      TLS_KEY = "${certificate}/key.pem";
    };
    serviceConfig = { Type = "notify"; ExecStart = "${python}/bin/python ${./outside.py}"; };
  };

  services.caddy = {
    enable = true;
    # Separate CAs, so that tests can tell which certificates were issued through ACME
    globalConfig = let
      authority = name: ''
        ca ${name} {
          intermediate_cn "${name}"
          root {
            cert ${./ca.crt}
            key ${./ca.key}
          }
        }
      '';
    in ''
      auto_https disable_redirects
      skip_install_trust
      on_demand_tls {
        ask http://localhost:8000/tls
      }
      servers {
        protocols h1 h2
      }
      pki {
        ${authority "letsencrypt"}
        ${authority "everyone-else"}
      }
    '';
    virtualHosts."https://".extraConfig = ''
      tls {
        on_demand
        issuer internal {
          ca everyone-else
        }
      }
      # Caddy retries with the staging server after a failure
      @letsencrypt host acme-v02.api.letsencrypt.org acme-staging-v02.api.letsencrypt.org
      handle @letsencrypt {
        rewrite /directory /acme/letsencrypt/directory
        acme_server {
          ca letsencrypt
          challenges dns-01
          resolvers 127.0.0.1:53
          allow_wildcard_names
        }
      }
      reverse_proxy localhost:8000
    '';
    virtualHosts."http://".extraConfig = "reverse_proxy localhost:8000";
  };

  virtualisation = { memorySize = 512; cores = 2; };
}
