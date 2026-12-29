# Upgrades a site with data from the last release, rolls it back, and upgrades it again
{ sites, lib, ... }:

let
  # uses its own nixpkgs
  release = builtins.getFlake "git+https://code.tecosaur.net/tec/organelles?allRefs=1&rev=${lib.trim (builtins.readFile ../previous-release)}";
in {
  sites = {
    released = sites.made-by release.lib.mkSite ./upgrade;
    current = sites.site ./upgrade;
  };
  script = ''
    deploy("released")
    add_person("ada", "rustical")
    alpha.succeed(
        "sudo -u $(systemctl show -P User forgejo) $(systemctl show -P ExecStart forgejo | grep -o '/nix/store/[^ ;]*/bin/[a-z]*' | head -1) "
        f"--work-path /var/lib/forgejo admin user create --username ada --email ada@example.net --password {PASSWORD} --must-change-password=false"
    )
    visit("https://code.example.org/api/v1/user/repos", options=f"-u ada:{PASSWORD} --json '{{\"name\": \"kept\", \"auto_init\": true}}'")

    def still_there():
        sign_in("ada")
        assert visit("https://cal.example.org/frontend/login/oidc", "ada", '--data ""')[1] == "https://cal.example.org/frontend/user/ada"
        assert "kept" in visit("https://code.example.org/api/v1/repos/ada/kept", options=f"-u ada:{PASSWORD}")[2]

    still_there()
    for site in ["current", "released", "current"]:
        deploy(site)
        with subtest(f"Data is preserved in {site}"):
            still_there()
    reboot()
  '';
}
