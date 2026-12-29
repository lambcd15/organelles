{ sites, lib, ... }:

let
  release = number: { with-database }: sites.site {
    hosts = by-name: {
      common = [ by-name.hardware-vm ];
      hosts = lib.genAttrs [ "alpha" "beta" ] (host: {
        server.authoritative = host == "alpha";
        modules = [ by-name.authelia by-name.lldap by-name.speedtest (changed number) (ledger with-database) ];
      }) // { gamma.modules = [ by-name.microbin ]; };
    };
    site = {
      domain = "example.org";
      dns.provider = "bunny";
      ha = { preference = [ "alpha" "beta" ]; failback-minutes = 1; };
      databases.postgres = lib.mkIf with-database { ledger.units.ledger = [ "alpha" "beta" ]; };
    };
  };
  # The difference between releases. slow-to-stop extends the switch, so that the role watcher runs during it
  changed = number: { pkgs, ... }: {
    systemd.services = lib.genAttrs [ "gatus" "lldap" "postgresql-ha-setup" ] (_: { environment.RELEASE = number; }) // {
      slow-to-stop = {
        wantedBy = [ "multi-user.target" ];
        environment.RELEASE = number;
        preStop = "sleep 12";
        serviceConfig = { Type = "oneshot"; RemainAfterExit = true; ExecStart = lib.getExe' pkgs.coreutils "true"; };
      };
    };
  };
  ledger = with-database: { config, ... }: {
    services.databases.track-primary = [ "ledger" ];
    users.users.ledger = { isSystemUser = true; group = "ledger"; };
    users.groups.ledger = { };
    systemd.services.ledger = {
      wantedBy = [ "multi-user.target" ];
      startLimitIntervalSec = 0;
      path = [ config.services.patroni.postgresqlPackage ];
      script = lib.optionalString with-database ''
        psql -d ledger -c 'CREATE TABLE IF NOT EXISTS entries (host text)' -c "INSERT INTO entries VALUES ('$HOSTNAME')"
      '' + "exec sleep infinity";
      serviceConfig = { User = "ledger"; Restart = "always"; RestartSec = 1; };
    };
  };
in {
  memory = 1536;
  sites = { first = release "1" { with-database = false; }; second = release "2" { with-database = true; }; };
  script = ''
    MESH = {}
    ALPHA = {"11.0.0.1", "2a11::1"}
    CONTROLS = {"etcd": 2379, "patroni": 8008, "valkey-ha": 6380, "valkey-ha-sentinel": 26379}


    def leading(host):
        """The current primary and serving host, according to a host."""
        known = machines[host].execute("cat /run/postgresql-ha-role/primary.env")[1]
        return re.findall("^DB_(?:PRIMARY|SERVING)=(.*)", known, re.M)


    def settled():
        status, cluster = as_unit("alpha", "patroni", f"curl -sf http://[{MESH['alpha']}]:8008/cluster")
        states = {member["name"]: member["state"] for member in json.loads(cluster)["members"]} if status == 0 else {}
        return states == {"alpha": "running", "beta": "streaming", "gamma": "streaming"} and all(
            leading(host) == ["alpha", "alpha"] for host in machines)


    def drop(machine, table, rule):
        """Drops packets that match a rule, until the table is deleted."""
        machine.succeed(
            f"nft add table inet {table}",
            f"nft add chain inet {table} input '{{ type filter hook input priority -10; }}'",
            f"nft add rule inet {table} input {rule} drop",
        )


    def sees(name, app, options=""):
        status, address, _ = visit(f"https://{app}.example.org/", name, options)
        return status == 200 and address == f"https://{app}.example.org/"


    with subtest("A new cluster starts, and users can sign in"):
        # the first host cannot start its databases without a quorum
        deploy("first", together=True)
        MESH = {host: machine.succeed("ip -6 -o address show wg0 scope global").split()[3].split("/")[0] for host, machine in machines.items()}
        until("alpha leads", settled)
        add_person("ada", "microbin")
        add_person("bob")
        for name in ["ada", "bob"]:
            sign_in(name)
        assert sees("ada", "speed") and sees("ada", "microbin")
        assert sees("bob", "speed") and not sees("bob", "microbin"), "bob is not in microbin's group"
        token = lldap_token("ada")
        _, address, _ = visit("https://microbin.example.org/")
        assert address.startswith("https://auth.example.org/?rd=https%3A%2F%2Fmicrobin.example.org%2F"), address

    with subtest("A host uses another's Authelia if its own is down"):
        beta.succeed("systemctl stop authelia-main")
        at_beta = "--resolve '*:443:11.0.0.2'"
        assert sees("ada", "speed", at_beta)
        assert visit("https://auth.example.org/", options=at_beta)[0] == 200
        beta.succeed("systemctl start authelia-main")

    with subtest("Database control ports require the right unit and password"):
        dial = {port: f"bash -c ': < /dev/tcp/{MESH['alpha']}/{port}'" for port in CONTROLS.values()}
        for host in machines:
            for unit, port in CONTROLS.items():
                client = "patroni" if unit in ("etcd", "patroni") else "valkey-ha"
                status, said = as_unit(host, client, dial[port])
                assert status == 0, f"{client} on {host} cannot reach {unit}: {said}"
                machines[host].fail(dial[port])
            assert refused(host), f"no refused connection was logged on {host}"
            switchover = f"curl -s -o /dev/null -w '%{{http_code}}' -d '{{\"leader\": \"alpha\"}}' http://[{MESH['alpha']}]:8008/switchover"
            assert (code := as_unit(host, "patroni", switchover)[1]) == "401", code
            for unit in ["valkey-ha", "valkey-ha-sentinel"]:
                _, said = as_unit(host, "valkey-ha", f"valkey-cli -h {MESH['alpha']} -p {CONTROLS[unit]} ROLE")
                assert "NOAUTH" in said, said

    with subtest("A release with a new database is deployed to a follower first"):
        activate("second", "beta")
        beta.succeed("systemctl is-active ledger")
        assert (restarts := beta.succeed("systemctl show -P NRestarts ledger").strip()) == "0", f"the ledger was restarted {restarts} times"

    with subtest("The leader restarts services from their new units"):
        deploy("second", on=["gamma", "alpha"])
        switched = alpha.succeed("stat -c %Y /etc/static").strip()
        for unit in ["gatus", "lldap", "postgresql-ha-setup"]:
            started = alpha.succeed(f"date +%s -d \"$(systemctl show -P ExecMainStartTimestamp {unit})\"").strip()
            assert int(started) >= int(switched), f"{unit} was started from its old unit, {int(switched) - int(started)}s before the new"
        assert settled()

    with subtest("The primary fails, gamma becomes leader and beta serves"):
        # gamma receives the last writes, but beta does not
        drop(beta, "behind", f"ip6 saddr {MESH['alpha']} tcp sport 5433")
        add_person("grace", "microbin")
        alpha.block()
        # home routers may answer pings for a host that is off
        drop(outside, "router", "ip daddr 11.0.0.1 meta l4proto { tcp, udp }")
        outside.succeed("ip address add 11.0.0.1/24 dev eth1")
        gamma.wait_until_succeeds("ping -c 1 -W 1 11.0.0.1", timeout=60)
        beta.succeed("nft delete table inet behind")
        until("DNS no longer points to alpha", lambda: {
            name for name, _, rdata in outside_records(offered=True) if rdata in ALPHA} == {"alpha.hosts.example.org"})
        until("gamma leads and beta serves", lambda: leading("beta") == ["gamma", "beta"])
        sign_in("grace", timeout=60)
        assert sees("grace", "speed") and sees("grace", "microbin")
        assert leading("beta") == ["gamma", "beta"], "beta became leader before sign-in could be tested with gamma"
        assert sees("ada", "speed") and sees("ada", "microbin"), "a session was lost"
        assert ask_lldap(token, "query ($id: String!) { user(userId: $id) { id } }", id="ada"), "beta's LLDAP rejects a token from alpha"

        def hosts_up():
            return {endpoint["name"]: endpoint["results"][-1]["success"] for endpoint in endpoints() if endpoint["group"] == "Hosts"}

        until("the status page shows alpha as down", lambda: hosts_up() == {"alpha": False, "beta": True, "gamma": True})
        # alerts are not checked, as the new aggregator ignores existing failures

    with subtest("Alpha starts without a leader, then rejoins and becomes primary"):
        outside.succeed("ip address delete 11.0.0.1/24 dev eth1", "nft delete table inet router")
        for machine in [beta, gamma]:
            drop(machine, "apart", "udp dport 51820 ip saddr 11.0.0.1")
            machine.succeed("nft add rule inet apart input udp dport 51820 ip6 saddr 2a11::1 drop")
        looks = "cat /proc/sys/kernel/random/boot_id; systemctl show -P NRestarts postgresql-ha-setup"
        boot = alpha.succeed(looks).split()[0]
        reboot(["alpha"], crash=True, wait=False)
        alpha.unblock()
        until("alpha has tried to find a leader twice", lambda: (seen := alpha.succeed(looks).split())[0] != boot and seen[1:] not in ([], ["0"]))
        assert not leading("alpha")
        assert not (failed := alpha.succeed("systemctl --failed --no-legend --plain").strip()), failed
        for machine in [beta, gamma]:
            machine.succeed("nft delete table inet apart")
        until("alpha leads", settled, timeout=240)
        healthy()
        assert sees("grace", "speed") and sees("ada", "microbin"), "a session was lost"
  '';
}
