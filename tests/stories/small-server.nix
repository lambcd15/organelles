# A public server: sign-in, relayed mail, upgrades, and a reboot while the DNS provider is down
{ sites, ... }:

let
  server = modules: sites.lone (by-name: with by-name; [ authelia lldap site-root rustical ] ++ modules by-name) (sites.relayed // {
    apps.transmission.auth.access.policy = "one_factor";
  });
in {
  sites = {
    first = server (_: [ ]);
    grown = server (by-name: with by-name; [ transmission paperless ]);
  };
  script = ''
    deploy("first")
    add_person("ada", "rustical")
    add_person("bob")
    sign_in("ada")
    sign_in("bob")

    def calendar(name):
        status, address, page = visit("https://cal.example.org/frontend/login/oidc", name, '--data ""')
        return status == 200 and address == f"https://cal.example.org/frontend/user/{name}"

    with subtest("An app only accepts users in its group"):
        assert calendar("ada")
        assert not calendar("bob")

    with subtest("Mail is sent through the relay"):
        assert "OK" in visit("https://auth.example.org/api/reset-password/identity/start", options="--json '{\"username\": \"ada\"}'")[2]
        until("ada receives a password reset", lambda: any("ada@example.net" in message["to"] for message in messages()))

    deploy("grown")
    join("ada", "admin")
    sign_in("ada") # groups are cached for the session

    with subtest("An app behind forward-auth only accepts its admins"):
        assert visit("https://torrent.example.org/")[1].startswith("https://auth.example.org/")
        assert visit("https://torrent.example.org/", "ada")[0] == 200
        assert visit("https://torrent.example.org/", "bob")[0] == 403

    with subtest("Forged sign-in headers are ignored"):
        for name in systems["grown"]["served"]:
            anyone, claimed = [visit(f"https://{name}/", options=options)[:2] for options in ("", "-H 'Remote-User: ada' -H 'Remote-Groups: admin'")]
            assert anyone[0] == claimed[0] and anyone[1].partition("?")[0] == claimed[1].partition("?")[0], f"{name} accepts a forged Remote-User header"

    with subtest("Data is preserved after a rollback and an upgrade"):
        deploy("first")
        assert calendar("ada")
        deploy("grown")

    with subtest("Reboot while the DNS provider is down, then recover"):
        provider_fails("timeout")
        reboot(wait=False)
        healthy(down=["Services on alpha: dns-pooler"], timeout=240)
        assert calendar("ada")
        provider_recovers()
        healthy()
  '';
}
