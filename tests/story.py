# Helpers for story scripts. The runner defines `machines`, the hosts by name, and `systems`, the system
# and expected status of each host in each site.
import json
import re
import time
from concurrent.futures import ThreadPoolExecutor

current = {}  # the site deployed to each machine


def now():
    """The current time on the machines, which can lag slightly behind this one."""
    return machines[next(iter(current))].succeed("date -u +%Y-%m-%dT%H:%M:%S").strip()


def deploy(site, on=None, down=(), timeout=300, together=False):
    """Deploys a site to all of its hosts, or to those given, and checks that it is healthy."""
    with subtest(f"deploy {site}"):
        start = time.time()
        hosts = on or systems[site]["hosts"]
        # two Authelias can race to create their tables, in which case one retries
        with ThreadPoolExecutor(len(hosts) if together else 1) as pool:
            list(pool.map(lambda host: activate(site, host, timeout, may_fail=together), hosts))
        print(f"DEPLOYED {site} in {time.time() - start:.0f}s")
        healthy(down=down)
        print(f"HEALTHY {site} in {time.time() - start:.0f}s")


def activate(site, host, timeout=300, may_fail=False):
    """Switches a machine to its system in a site, and returns the output."""
    machine, system = machines[host], systems[site]["hosts"][host]["system"]
    machine.succeed(f"nix-env -p /nix/var/nix/profiles/system --set {system}")
    status, said = machine.execute(f"{system}/bin/switch-to-configuration test 2>&1", timeout=timeout)
    current[host] = site
    assert may_fail or status == 0, f"{host} failed to switch to {site}:\n{said}"
    return said


def reboot(on=None, crash=False, wait=True):
    """Reboots machines into their deployed system with kexec."""
    for host in on or current:
        machine, system = machines[host], systems[current[host]]["hosts"][host]["system"]
        boot = machine.succeed("cat /proc/sys/kernel/random/boot_id")
        machine.succeed(
            f"kexec --load {system}/kernel --initrd={system}/initrd --append=\"$("
            f"sed 's|init=[^ ]*|init={system}/init|' /proc/cmdline) $(cat {system}/kernel-params)\""
        )
        # run outside this shell, which the reboot would interrupt
        machine.succeed(f"systemd-run --on-active=1 {'kexec --exec' if crash else 'systemctl kexec'}")
        machine.connected = False
        if wait:
            machine.wait_for_unit("multi-user.target", timeout=180)
            assert boot != machine.succeed("cat /proc/sys/kernel/random/boot_id"), f"{host} did not reboot"
    if wait:
        healthy()


def as_unit(host, unit, command):
    """Runs a command in the confinement slice of a unit, and returns its status and output."""
    program, _, arguments = command.partition(" ")
    unit_slice = f"confine-{unit.replace('-', '_')}.slice"
    return machines[host].execute(f"systemd-run -q --collect --wait --pipe --slice={unit_slice} $(command -v {program}) {arguments}")


def until(what, condition, timeout=120):
    start = time.time()
    while not (result := condition()):
        assert time.time() - start < timeout, f"timed out after {timeout}s: {what}"
        time.sleep(1)
    print(f"AFTER {time.time() - start:.0f}s: {what}")
    return result


def endpoints():
    """Results from the status page, on whichever machine is running it."""
    for host in current:
        port = systems[current[host]]["status-port"]
        status, out = as_unit(host, "gatus-aggregator-report", f"curl -sf http://localhost:{port}/api/v1/endpoints/statuses")
        if status == 0:
            return json.loads(out)
    return []


def healthy(down=(), timeout=120):
    """Waits until every check on the status page passes, using only results from after this call."""
    since = now()
    running = {host: machines[host] for host in current if machines[host].booted}
    for host, machine in running.items():
        system = systems[current[host]]["hosts"][host]["system"]
        assert machine.succeed("readlink -f /run/current-system").strip() == system, f"{host} is running the wrong system"
        machine.wait_until_succeeds('test -z "$(systemctl list-jobs --no-legend)"', timeout=timeout)
        # restarted to get new results immediately, rather than within a minute
        machine.succeed("systemctl try-restart 'gatus-aggregator-*'")
    site = systems[current[next(iter(running))]]
    restarted = {host: restart_counts(host) for host in running}
    promised, deadline = {*site["promised"], *site["polled"]}, time.time() + timeout
    last = None
    while True:
        up = {
            name
            for endpoint in endpoints()
            for name in [f"{endpoint['group']}: {endpoint['name']}"]
            if (results := endpoint.get("results"))
            and results[-1]["success"]
            and (name in site["polled"] or results[-1]["timestamp"] >= since)
        }
        if promised - up == set(down):
            break
        if time.time() > deadline:
            for machine in running.values():
                print(machine.execute("systemctl list-units --state=failed,activating --no-legend --plain; journalctl -b -p warning -n 40 --no-pager")[1])
            raise AssertionError(f"down: {sorted(promised - up)}, expected: {sorted(down)}")
        waiting = sorted(promised - up)
        if waiting != last: print(f"{time.time() - deadline + timeout:.0f}s: waiting for {waiting}")
        last = waiting
        time.sleep(1)
    if not down:
        visited(site)
    for host, machine in running.items():
        failed = machine.succeed("systemctl --failed --no-legend --plain").strip()
        assert not failed or down, f"failed units on {host}: {failed}"
        restless = [unit for unit, times in restart_counts(host).items() if times > restarted[host].get(unit, 0) + 1]
        assert not restless, f"services keep restarting on {host}: {restless}"
        orphans = machine.succeed("systemctl list-units --type=service --state=active --no-legend --plain | awk '$2 == \"not-found\"'").strip()
        assert not orphans, f"still running on {host} after being removed: {orphans}"
        quiet(host)


def restart_counts(host):
    shown = machines[host].succeed("systemctl show '*.service' --property=Id,NRestarts")
    units = [dict(line.split("=", 1) for line in unit.splitlines()) for unit in shown.strip().split("\n\n")]
    return {unit["Id"]: int(unit["NRestarts"]) for unit in units}


def visited(site, timeout=90):
    """Waits until every public name responds over HTTPS with a trusted certificate."""
    script = "; ".join(
        f"echo {name} $(curl -s -o /dev/null -m 10 -w '%{{http_code}}' https://{name})" for name in site["served"]
    )
    deadline = time.time() + timeout
    while refused := [line for line in outside.succeed(f"{{ {script}; }}").splitlines() if not re.search(" [234]..$", line)]:
        assert time.time() < deadline, f"no response from: {refused}"
        time.sleep(3)


def refused(host):
    """Connections that confinement has refused since the last call."""
    return machines[host].succeed("journalctl -k -q -o cat --cursor-file=/tmp/refused --grep='^confine: ' || true").strip()


def quiet(host):
    assert not (connections := refused(host)), f"confinement on {host} refused: {connections}"
