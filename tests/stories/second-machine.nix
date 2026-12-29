# Adds a second host, moves an app to it, and then removes the host
{ sites, lib, ... }:

let
  site-of = hosts: sites.site {
    hosts = by-name: {
      common = [ by-name.hardware-vm ];
      hosts = lib.mapAttrs (name: names: { server.authoritative = name == "alpha"; modules = map (name: by-name.${name}) names; }) hosts;
    };
    site = { domain = "example.org"; dns.provider = "cloudflare"; databases.host = "alpha"; };
  };
  home = [ "authelia" "lldap" "site-root" ];
in {
  sites = {
    alone = site-of { alpha = home ++ [ "rustical" ]; };
    joined = site-of { alpha = home ++ [ "rustical" ]; beta = [ "syncthing" ]; };
    moved = site-of { alpha = home; beta = [ "syncthing" "rustical" ]; };
  };
  script = ''
    deploy("alone", on=["alpha"])
    add_person("ada", "rustical")
    sign_in("ada")

    with subtest("A user signs in to an app"):
        status, address, page = visit("https://cal.example.org/frontend/login/oidc", "ada", '--data ""')
        assert status == 200 and address.startswith("https://cal.example.org/frontend/user/ada"), (status, address)

    deploy("joined")
    join("ada", "syncthing")
    deploy("moved")

    with subtest("DNS points to the app's new host"):
        assert {(kind, rdata) for name, kind, rdata in outside_records() if name == "cal.example.org"} == {("A", "11.0.0.2"), ("AAAA", "2a11::2")}

    with subtest("OIDC and LDAP sign-in work from the new host"):
        status, address, page = visit("https://cal.example.org/frontend/login/oidc", "ada", '--data ""')
        assert status == 200 and address.startswith("https://cal.example.org/frontend/user/ada"), (status, address)
        signing_in = lambda password: visit("https://syncthing.example.org/rest/noauth/auth/password",
            options=f"--json '{json.dumps(dict(username='ada', password=password))}'")[0]
        assert (signing_in(PASSWORD), signing_in("wrong")) == (204, 403)

    reboot(on=["beta"], crash=True)

    with subtest("Records are removed with the second host"):
        beta.crash()
        del current["beta"]
        deploy("alone", on=["alpha"])
        gone = lambda: not any(rdata in ("11.0.0.2", "2a11::2") for name, kind, rdata in outside_records())
        # dns-pooler does not delete records in its first minute
        until("the second host's records are gone", gone)
  '';
}
