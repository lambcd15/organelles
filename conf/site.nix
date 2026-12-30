# Everything particular to this site; the apps and modules stay generic
{
  domain = "tail7a4362.ts.net";
  dns.provider = "tailscale";
  # Each a machine in the tailnet, to share with other people's; Authelia comes with them
  tailnet.shared-apps = [ "immich" "home-assistant" "sftpgo" ];
  # mail's records are apps/mail/stalwart.nix's
  server.admin = {
    hashedPassword = "$y$j9T$sClB16A3JbID6RKy6OZKC/$pxkA5X1pDpsh4XinWxc3om211a7ieeKI1mpL5YBnoC7";
    authorizedKeys = [ "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtNKYtIlcqv5KYqZZ6V6FufzdFpwit5aFM24wH4wP8w lambcd@cfd" ];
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
      username = "dell.r720.lamb@gmail.com";
      # password: the app password, from a secret file, not written here
      # spf = "include:spf.smtp2go.com";
      # records = [
      #   { name = "mailbounces"; type = "CNAME"; value = "return.smtp2go.net."; }
      #   { name = "s766060._domainkey"; type = "CNAME"; value = "dkim.smtp2go.net."; }
      #   { name = "mailtrack"; type = "CNAME"; value = "track.smtp2go.net."; }
      # ];
    };
  };
  monitoring.others.r720 = "192.168.0.202:9100";
  front-screen.time-zone = "Australia/Perth";
  data-protection.backup.key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOdn40xv0jTBrjJizNAjE9Hd5kLKStkJw8+MLAyqC2VM spitfire-backup@r720";
  drive-health.report-at = "Mon 07:00 Australia/Perth";
  accent = {
    primary = "#F55927";
    secondary = "#039AEB";
  };
  apps = {
    # beszel.publicKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIL6RP5omIbCzQsC/NizUg56JgpgMdl0/VXmCAE0VyJlq";
    home-assistant.subdomain = "home";
    sftpgo.subdomain = "storage";
  };
}
