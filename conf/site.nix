# Everything particular to this site; the apps and modules stay generic
{
  domain = "tail7a4362.ts.net";
  dns.provider = "tailscale";
  # Each a machine in the tailnet, to share with other people's; Authelia comes with them
  tailnet.shared-apps = [ "immich" "home-assistant" "sftpgo" ];
  # mail's records are apps/mail/stalwart.nix's
  server.admin = {
    # the password is secrets/credentials/admin-password-hash.age
    authorizedKeys = [ "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtNKYtIlcqv5KYqZZ6V6FufzdFpwit5aFM24wH4wP8w admin" ];
  };
  mail = {
    # domains."tecosaur.net" = {
    #   users = [ "tec" ];
    #   addresses = [ "{user}@{domain}" ];
    #   filing = "{location}@{user}.{domain}";
    #   catch-all = "tec";
    #   catch-subdomains = "tec";
    # };
    # admins = [ "tec" ];
    # # Bodies live on nucleus's bulk volume, and spill to the light nodes while it is down
    # storage = {
    #   primary = { nucleus = 1000000000000; };
    #   overflow = { golgi = 10000000000; centrosome = 10000000000; };
    #   overflow-quota-bytes = 2000000000;
    #   cache-bytes = { golgi = 4000000000; };
    # };
    relay = {
      host = "smtp.gmail.com";
      port = 587;                       # STARTTLS; 465 also works if this option means implicit TLS
      # the account and its app password are secrets/credentials/{relay-username,stalwart-relay}.age
      # spf = "include:spf.smtp2go.com";
      # records = [
      #   { name = "mailbounces"; type = "CNAME"; value = "return.smtp2go.net."; }
      #   { name = "s766060._domainkey"; type = "CNAME"; value = "dkim.smtp2go.net."; }
      #   { name = "mailtrack"; type = "CNAME"; value = "track.smtp2go.net."; }
      # ];
    };
  };
  # POSIX signs: UTC+8
  front-screen.time-zone = "Etc/GMT-8";
  data-protection.timezone = "Etc/GMT-8";
  drive-health.report-at = "Mon 07:00 Etc/GMT-8";
  # [ °C of the hottest hard drive, fan % ]. Cool drives
  # matter more than quiet. The first speeds are what the firmware runs them at
  fan-control.fans = {
    "Drive bays" = { channel = 5; profile = [ [ 35 31 ] [ 40 60 ] [ 43 85 ] [ 45 100 ] ]; };
    "Base" = { channel = 3; profile = [ [ 35 39 ] [ 40 60 ] [ 43 85 ] [ 45 100 ] ]; };
  };
  monitoring.others.r720 = "192.168.0.202:9100";
  data-protection.backup.key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOdn40xv0jTBrjJizNAjE9Hd5kLKStkJw8+MLAyqC2VM spitfire-backup@r720";
  accent = {
    primary = "#F55927";
    secondary = "#039AEB";
  };
  apps = {
    # beszel.publicKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIL6RP5omIbCzQsC/NizUg56JgpgMdl0/VXmCAE0VyJlq";
    adguard-home.lan-address = "192.168.0.201";
    home-assistant.subdomain = "home";
    sftpgo.subdomain = "storage";
    storage-limits.time-zone = "Etc/GMT-8";
  };
}
