#!/usr/bin/env python3
"""What a server's status report would say, as metrics for node_exporter's textfile collector.

machine_metrics.py OUTPUT.prom [/mount=Name ...]

One file for every kind of server: each reading is taken where its tool or file exists, and one
that fails is left out rather than costing the rest. Every machine uses the same names, so the
site draws them alike.
"""

import collections
import glob
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import time

DAY = 86400
TOP = 5  # processes shown
BUSY_CORES = 18  # as many as the simulations run on
STATE = pathlib.Path(os.environ.get("STATE_DIRECTORY", "/var/lib/machine-metrics"))
RUN = pathlib.Path("/run/machine-metrics")
PROXMOX_BACKUP_DAYS = 8  # how old a guest's newest backup may get while the server is in use
SPITFIRE_BACKUP = pathlib.Path("/var/lib/nas-power/spitfire-backup.json")
DRIVE_HEALTH = pathlib.Path("/run/drive-health/status.json")

lines = []


def put(name, value, **labels):
    if value is None:
        return
    text = ",".join('%s="%s"' % (key, re.sub(r'["\\\n]', " ", str(label))) for key, label in labels.items())
    lines.append(f"{name}{{{text}}} {value}")


def run(*command, timeout=20):
    done = subprocess.run(command, capture_output=True, text=True, timeout=timeout, check=False)
    return done.stdout


def read(path, default=None):
    try:
        return pathlib.Path(path).read_text().strip()
    except (OSError, UnicodeDecodeError):
        return default


def number(text):
    found = re.search(r"-?\d+(\.\d+)?", text or "")
    return float(found[0]) if found else None


def sensors():
    """Dell's own sensors, by IPMI."""
    if not shutil.which("ipmitool"):
        return
    for kind in ("temperature", "fan"):
        for row in run("ipmitool", "sdr", "type", kind).splitlines():
            cells = [cell.strip() for cell in row.split("|")]
            if len(cells) < 5 or not re.search(r"degrees C|RPM", cells[4]):
                continue
            name = cells[0]
            if kind == "fan":
                put("machine_fan_rpm", number(cells[4]), fan=re.sub(r"\s*RPM$", "", name))
            elif "exhaust" in name.lower():
                put("machine_temperature_celsius", number(cells[4]), part="Exhaust air")
            elif "inlet" in name.lower():
                put("machine_temperature_celsius", number(cells[4]), part="Intake air")


def chips():
    """The processor's hottest sensor, and any fans the kernel knows."""
    hottest = None
    for chip in glob.glob("/sys/class/hwmon/hwmon*"):
        name = read(f"{chip}/name", "")
        if name in ("coretemp", "k10temp", "zenpower"):
            temps = [int(t) / 1000 for t in map(read, glob.glob(f"{chip}/temp*_input")) if t]
            hottest = max(temps + ([hottest] if hottest else []), default=None)
        for fan in glob.glob(f"{chip}/fan*_input"):
            rpm = read(fan)
            if rpm and int(rpm):
                put("machine_fan_rpm", rpm, fan=read(fan.replace("_input", "_label")) or f"{name} {os.path.basename(fan)[:4]}")
    put("machine_temperature_celsius", hottest, part="Processor")


def rapl():
    """Energy the processor has used, by package, in microjoules since it last wrapped round."""
    return {zone: int(read(f"{zone}/energy_uj")) for zone in glob.glob("/sys/class/powercap/intel-rapl:?")
            if read(f"{zone}/energy_uj")}


def rapl_used(before, after):
    """Joules between two of those."""
    return sum((after[zone] - start) % (int(read(f"{zone}/max_energy_range_uj") or 2**32) + 1)
               for zone, start in before.items() if zone in after) / 1e6


def power(before, began):
    """Watts now, and energy added up: the whole server's from those watts where it can tell, else the
    processor's own count."""
    source, watts, after = "whole server", None, {}
    if shutil.which("ipmitool"):
        found = re.search(r"Instantaneous power reading:\s*(\d+)", run("ipmitool", "dcmi", "power", "reading"))
        watts = float(found[1]) if found else None
    elif before:
        source, after = "processor only", rapl()
        watts = rapl_used(before, after) / (time.monotonic() - began)
    if watts is None:
        return
    now, boot = time.time(), read("/proc/sys/kernel/random/boot_id")
    path = STATE / "energy.json"
    try:
        kept = json.loads(path.read_text())
    except (OSError, ValueError):
        kept = {"total": 0, "boot": None}
    if kept["boot"] != boot:
        kept.update(boot=boot, boot_start=kept["total"], at=None)
    # a gap is time it was not measured, not time at the old reading
    if kept["at"] and 0 < now - kept["at"] < 600:
        if after and kept.get("processor"):
            used = rapl_used(kept["processor"], after)
            kept["total"] += used
            watts = used / (now - kept["at"])
        else:
            kept["total"] += kept["watts"] * (now - kept["at"])
    put("machine_power_watts", round(watts, 1), source=source)
    kept.update(at=now, watts=watts, processor=after)
    partial = path.with_suffix(".partial")
    partial.write_text(json.dumps(kept))
    partial.replace(path)
    put("machine_energy_joules_total", round(kept["total"]), source=source)
    put("machine_energy_since_start_joules", round(kept["total"] - kept["boot_start"]), source=source)


def ticks():
    """Processor time used by each process so far, as (id, start): (name, ticks)."""
    found = {}
    for stat in glob.glob("/proc/[0-9]*/stat"):
        text = read(stat)
        if text:
            name, rest = text[text.index("(") + 1:text.rindex(")")], text[text.rindex(")") + 2:].split()
            found[stat, rest[19]] = name, int(rest[11]) + int(rest[12])
    return found


def show_processes(where, usage, counts):
    for name, percent in sorted(usage.items(), key=lambda row: -row[1])[:TOP]:
        if percent >= 0.5:
            put("machine_process_cpu_percent", round(percent, 1), where=where, process=name)
            put("machine_process_count", counts[name], where=where, process=name)


def processes(before, waited):
    usage, counts = collections.Counter(), collections.Counter()
    for key, (name, used) in ticks().items():
        if key[0] == f"/proc/{os.getpid()}/stat":
            continue  # this script, which is not there otherwise
        # kernel workers are named for what they last did
        name = re.sub(r"^(kworker)/.*", r"\1", name)
        counts[name] += 1
        usage[name] += 100 * (used - before.get(key, (name, used))[1]) / os.sysconf("SC_CLK_TCK") / waited
    show_processes("this server", usage, counts)


def cores():
    speeds = sorted(map(float, re.findall(r"cpu MHz\s*:\s*([\d.]+)", read("/proc/cpuinfo", ""))), reverse=True)[:BUSY_CORES]
    if speeds:
        put("machine_busy_core_mhz", round(sum(speeds) / len(speeds)), cores=len(speeds))


def drives():
    """Each drive's temperature and health; a sleeping one is left asleep."""
    if DRIVE_HEALTH.exists():
        # spitfire's drive-health module has read them already, once a day
        for drive in json.loads(DRIVE_HEALTH.read_text())["drives"]:
            put("machine_drive_ok", int(drive["healthy"]), drive=drive["device"] or "gone", model=drive["model"],
                problem="; ".join(drive["problems"]))
        for chip in glob.glob("/sys/class/hwmon/hwmon*"):
            if read(f"{chip}/name") in ("drivetemp", "nvme"):
                block = glob.glob(f"{chip}/device/block/*") + glob.glob(f"{chip}/device/nvme*n1") + glob.glob(f"{chip}/device/device/nvme*n1")
                heat = read(f"{chip}/temp1_input")
                if block and heat:
                    put("machine_drive_temperature_celsius", int(heat) / 1000, drive=os.path.basename(block[0]))
        return
    smartctl = shutil.which("smartctl")
    if not smartctl:
        return
    # The idle check takes a process called smartctl for a drive test that must not be cut short
    RUN.mkdir(exist_ok=True)
    reader = RUN / "read-drive"
    if not reader.is_symlink():
        reader.symlink_to(smartctl)
    for block in sorted(glob.glob("/sys/block/sd*")):
        name = os.path.basename(block)
        if read(f"{block}/removable") == "1":
            continue
        try:
            raw = json.loads(run(str(reader), "--json", "-n", "standby", "-i", "-H", "-A", f"/dev/{name}"))
        except (ValueError, subprocess.SubprocessError):
            continue
        model = raw.get("model_name") or raw.get("scsi_model_name") or raw.get("product") or "drive"
        put("machine_drive_temperature_celsius", (raw.get("temperature") or {}).get("current"), drive=name)
        passed = (raw.get("smart_status") or {}).get("passed")
        if passed is not None:
            put("machine_drive_ok", int(passed), drive=name, model=model,
                problem="" if passed else "the drive reports that it is failing")


def pools():
    if not shutil.which("zpool"):
        return
    for row in run("zpool", "list", "-H", "-o", "name,health").splitlines():
        name, health = row.split("\t")
        used, free = run("zfs", "list", "-Hp", "-o", "used,avail", name).split()
        put("machine_storage_ok", int(health == "ONLINE"), storage=name, state=health.lower())
        put("machine_storage_used_bytes", used, storage=name)
        put("machine_storage_free_bytes", free, storage=name)


def mounts(wanted):
    for mount, name in wanted:
        fs = os.statvfs(mount)
        used = (fs.f_blocks - fs.f_bfree) * fs.f_frsize
        # bcachefs counts every copy as used, but only what new files could fill as available
        if fs.f_bavail < 0.9 * fs.f_bfree:
            used = used * fs.f_bavail // fs.f_bfree
        put("machine_storage_used_bytes", used, storage=name)
        put("machine_storage_free_bytes", fs.f_bavail * fs.f_frsize, storage=name)


def proxmox():
    """Its guests, what the running ones are doing, and the age of each one's newest backup."""
    if not shutil.which("pvesh"):
        return
    guests = json.loads(run("pvesh", "get", "/cluster/resources", "--type", "vm", "--output-format", "json"))
    names = {}
    for guest in guests:
        kind = "VM" if guest.get("type") == "qemu" else "CT"
        label = names[str(guest["vmid"])] = f"{kind} {guest['vmid']} {guest.get('name', '')}".strip()
        running = guest.get("status") == "running"
        put("machine_guest_running", int(running), guest=label)
        if running:
            put("machine_guest_cpu_percent", round(100 * guest.get("cpu", 0), 1), guest=label)
            put("machine_guest_cores", guest.get("maxcpu"), guest=label)
            put("machine_guest_memory_bytes", guest.get("mem"), guest=label)
            put("machine_guest_memory_limit_bytes", guest.get("maxmem"), guest=label)
            if kind == "VM":
                try:
                    inside(guest["vmid"], label)
                except (ValueError, IndexError, subprocess.SubprocessError):
                    pass  # no guest agent, or it is busy
    backups(names)


def inside(vmid, label):
    """The second of top's two looks: its first is each process's average since it started."""
    reply = json.loads(run("qm", "guest", "exec", str(vmid), "--timeout", "10", "--", "sh", "-c",
                           "top -b -n 2 -d 1 -w 200 | awk '/^top -/ {n++} n == 2'"))
    usage, counts, table = collections.Counter(), collections.Counter(), False
    for row in reply.get("out-data", "").splitlines():
        cells = row.split()
        if cells[:1] == ["PID"]:
            table = True
        elif table and len(cells) >= 12:
            name = re.sub(r"^(kworker)/.*", r"\1", cells[11])
            counts[name] += 1
            usage[name] += float(cells[8].replace(",", "."))
    show_processes(label, usage, counts)


def backups(names):
    newest = {}
    for store in json.loads(run("pvesh", "get", "/storage", "--output-format", "json")):
        if "backup" not in store.get("content", ""):
            continue
        for row in run("pvesm", "list", store["storage"], "--content", "backup").splitlines()[1:]:
            stamp = re.search(r"vzdump-\w+-(\d+)-(\d{4}_\d\d_\d\d-\d\d_\d\d_\d\d)", row)
            if stamp:
                at = time.mktime(time.strptime(stamp[2], "%Y_%m_%d-%H_%M_%S"))
                newest[stamp[1]] = max(at, newest.get(stamp[1], 0))
    for vmid, label in names.items():
        at = newest.get(vmid)
        put("backup_expected", 1, backup=label)
        if at:
            put("backup_last_good_seconds", int(at), backup=label)
            put("backup_overdue_at_seconds", int(at + PROXMOX_BACKUP_DAYS * DAY), backup=label, counts="while on")
    node = os.uname().nodename.split(".")[0]
    tasks = json.loads(run("pvesh", "get", f"/nodes/{node}/tasks", "--typefilter", "vzdump", "--limit", "1",
                           "--source", "archive", "--output-format", "json"))
    for task in tasks:
        status = task.get("status", "")
        put("backup_last_run_ok", int(status == "OK" or status.startswith("WARNINGS")), backup="Dell's virtual machines",
            result="ok" if status == "OK" else re.sub(r"\d{3,}", "", status)[:80])
        put("backup_last_run_seconds", task.get("endtime"), backup="Dell's virtual machines")


def spitfire_backup():
    if not shutil.which("pvesh"):
        return
    label = "spitfire's files"
    put("backup_expected", 1, backup=label)
    if not SPITFIRE_BACKUP.exists():
        return
    last = json.loads(SPITFIRE_BACKUP.read_text())
    words = {"ok": "ok", "no-room": "some folders did not fit", "failed": "some folders could not be copied",
             "unreachable": "could not reach spitfire"}
    # what did not fit is a warning of its own, below
    put("backup_last_run_ok", int(last["result"] in ("ok", "no-room")), backup=label,
        result=last.get("error") or words.get(last["result"], last["result"]))
    put("backup_last_run_seconds", last.get("checked"), backup=label)
    put("backup_last_good_seconds", last.get("last_good"), backup=label)
    put("backup_overdue_at_seconds", last.get("overdue"), backup=label, counts="always")
    for item in last.get("items") or []:
        put("backup_folder_ok", int(item["result"] == "ok"), backup=label, folder=item["path"],
            result={"ok": "copied", "no-room": "did not fit", "failed": "could not be copied"}.get(item["result"], item["result"]))


def idle():
    """Whether the server means to turn itself off, as nas-idle-shutdown.sh sees it."""
    conf = read("/etc/default/nas-power")
    if conf is None:
        return
    limit = int(re.search(r"^IDLE_MINUTES=(\d+)", conf, re.M)[1])
    since = read("/run/nas-idle/idle_since")
    if run("systemctl", "is-active", "nas-idle-shutdown.timer").strip() != "active":
        state = "Turned off, stays on"
    elif os.path.exists("/run/nas-stay-awake"):
        state = "Held on"
    elif since:
        state = f"Idle, turns off after {limit} min"
        put("machine_idle_seconds", int(time.time() - int(since)))
    else:
        state = "In use"
    put("machine_idle_shutdown", 1, state=state)
    active = run("systemctl", "is-active", "r720-fan").strip() == "active"
    put("machine_fan_curve", 1, state="Quiet curve" if active else "Dell automatic")


def addresses():
    lan = re.search(r"src (\S+)", run("ip", "-4", "route", "get", "1.1.1.1"))
    tailnet = re.search(r"inet (100\.\S+)/", run("ip", "-4", "addr", "show", "dev", "tailscale0"))
    put("machine_address", 1, lan=lan[1] if lan else "none", tailscale=tailnet[1] if tailnet else "not connected")


def main():
    output, wanted = pathlib.Path(sys.argv[1]), [entry.split("=", 1) for entry in sys.argv[2:]]
    STATE.mkdir(parents=True, exist_ok=True)
    process_start, energy_start, began = ticks(), rapl(), time.monotonic()
    time.sleep(2)
    waited = time.monotonic() - began
    steps = [lambda: processes(process_start, waited), lambda: power(energy_start, began), sensors, chips, cores,
             drives, pools, lambda: mounts(wanted), proxmox, spitfire_backup, idle, addresses]
    for step in steps:
        kept = len(lines)
        try:
            step()
        except (OSError, ValueError, LookupError, TypeError, subprocess.SubprocessError) as error:
            # half a reading may mislead
            del lines[kept:]
            print(f"skipped a reading: {type(error).__name__}: {error}", file=sys.stderr)
    # node_exporter only takes one block per name
    partial = output.with_suffix(".partial")
    partial.write_text("\n".join(sorted(lines)) + "\n")
    partial.chmod(0o644)
    partial.replace(output)


if __name__ == "__main__":
    main()
