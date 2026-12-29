"""The front screen's own pages, for aoostar-lcd-cards.

Each page measures in collect() and draws in render(). Everything is read
without root: /proc, /sys, and each app's own health address.
"""

import concurrent.futures
import glob
import json
import os
import re
import socket
import time
import urllib.error
import urllib.request

import psutil

from aoostar_lcd import Card

CPU_CHIPS = ("k10temp", "zenpower", "coretemp")


def size(value):
    if value is None:
        return "-"
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if value < 1024 or unit == "TiB":
            return f"{value:.0f} {unit}" if value >= 10 or unit == "B" else f"{value:.1f} {unit}"
        value /= 1024


def volume(path):
    """Space as new files see it: bcachefs reports the raw size, but halves what
    is available for a second copy, so the total is scaled the same way."""
    fs = os.statvfs(path)
    if not fs.f_blocks or not fs.f_bfree:
        return {"free": 0, "total": fs.f_blocks * fs.f_frsize, "percent": 100.0}
    return {
        "free": fs.f_bavail * fs.f_frsize,
        "total": fs.f_blocks * fs.f_bavail // fs.f_bfree * fs.f_frsize
        if fs.f_bavail < 0.9 * fs.f_bfree
        else fs.f_blocks * fs.f_frsize,
        "percent": 100 * (fs.f_blocks - fs.f_bfree) / fs.f_blocks,
    }


def probe(app):
    try:
        with urllib.request.urlopen(app["url"], timeout=5) as reply:
            return reply.status == app["status"] if app.get("status") else 200 <= reply.status < 300
    except urllib.error.HTTPError as error:
        return error.code == app.get("status")
    except (OSError, ValueError):
        return False


_apps = {"at": None, "rows": []}


def check_apps(apps):
    """Every app's health, asked at most twice a minute however many pages want it."""
    now = time.monotonic()
    if _apps["at"] is None or now - _apps["at"] >= 30:
        with concurrent.futures.ThreadPoolExecutor(8) as pool:
            up = list(pool.map(probe, apps))
        _apps.update(at=now, rows=[{"name": a["name"], "up": u} for a, u in zip(apps, up)])
    return _apps["rows"]


def read(path):
    try:
        with open(path, encoding="utf-8") as handle:
            return handle.read().strip()
    except OSError:
        return None


def temperature(block):
    """A block device's temperature in degrees, from drivetemp or the NVMe driver."""
    for pattern in ("device/hwmon/hwmon*/temp1_input", "device/hwmon*/temp1_input"):
        for path in glob.glob(os.path.join(block, pattern)):
            value = read(path)
            if value is not None:
                return round(int(value) / 1000)
    return None


def drives(mount, sysfs="/sys/fs/bcachefs", block_root="/sys/class/block"):
    """The filesystem's own members: a drive that dropped out is still listed, without a block link."""
    source = next((p.device for p in psutil.disk_partitions(all=True) if p.mountpoint == mount and p.fstype == "bcachefs"), "")
    first = os.path.basename(os.path.realpath(source.split(":")[0]))
    link = os.path.join(block_root, first, "bcachefs")
    if first and os.path.exists(link):
        filesystem = os.path.dirname(os.path.realpath(link))
    else:
        return None
    rows = []
    for member in glob.glob(os.path.join(filesystem, "dev-*")):
        label = read(os.path.join(member, "label")) or ""
        state = read(os.path.join(member, "state")) or "?"
        chosen = re.search(r"\[(\w+)\]", state)  # some versions list every state, the current in brackets
        state = chosen.group(1) if chosen else state
        block = os.path.join(member, "block")
        present = os.path.exists(block)
        fast = False
        degrees = None
        if present:
            block = os.path.realpath(block)
            if os.path.exists(os.path.join(block, "partition")):
                block = os.path.dirname(block)
            fast = read(os.path.join(block, "queue/rotational")) == "0"
            degrees = temperature(block)
        number = re.search(r"(\d+)$", label)
        kind = "NVMe" if fast or ".hot." in label else "Drive"
        index = int(member.rsplit("-", 1)[1])
        rows.append({
            "name": f"{kind} {number.group(1) if number else index}",
            "state": state if present else "missing",
            "temp": degrees,
            "device": os.path.basename(block) if present else None,
            "order": [kind, int(number.group(1)) if number else index],
        })
    return sorted(rows, key=lambda row: row["order"])


def drive_health(path):
    """The daily drive check's findings by device name; none if it is missing or stale."""
    try:
        report = json.loads(read(path) or "{}")
        if time.time() - report.get("updated", 0) > 3 * 86400:
            return {}
        # one that has gone has no device; the filesystem's own list already shows it missing
        return {drive["device"]: drive for drive in report.get("drives", []) if drive["device"]}
    except (ValueError, TypeError, KeyError, AttributeError):
        return {}


def all_drives(mount, health):
    """The data drives, then the one the system starts from, each with what the drive check found."""
    data = drives(mount) or [{"name": "Data drives", "state": None, "temp": None}]
    boot = drives("/") or [{"state": None, "temp": None}]
    found = drive_health(health)
    rows = [*data, {**boot[0], "name": "Boot"}]
    for row in rows:
        report = found.get(row.get("device"), {})
        row["wear"] = report.get("wear_percent")
        row["failing"] = report.get("healthy") is False
    return rows


def grid(canvas, cells, columns, top=120):
    rows = max(1, -(-len(cells) // columns))
    width = canvas.content_width / columns
    height = min(130, (canvas.bottom - canvas.top - 70) / rows)
    for i, (label, value, color) in enumerate(cells):
        x = canvas.left + i % columns * width
        y = canvas.top + top - 20 + i // columns * height
        canvas.text((x, y), label, size=min(28, int(height * 0.24)), color="muted", anchor="ls", max_width=width - 14)
        canvas.text((x, y + height * 0.42), value, size=min(46, int(height * 0.4)), color=color, anchor="ls", max_width=width - 14)


class Overview(Card):
    type_name = "overview"
    defaults = {"apps": []}

    def configure(self, options):
        self._cpu = None

    def collect(self):
        times = psutil.cpu_times()
        total, idle = sum(times), times.idle + times.iowait
        cpu = None
        if self._cpu and total > self._cpu[0]:
            cpu = 100 * (1 - (idle - self._cpu[1]) / (total - self._cpu[0]))
        self._cpu = (total, idle)
        chips = psutil.sensors_temperatures()
        degrees = next((chips[c][0].current for c in CPU_CHIPS if chips.get(c)), None)
        memory = psutil.virtual_memory()
        apps = check_apps(self.options["apps"])
        return {
            "host": socket.gethostname(),
            "address": self.address(),
            "uptime": time.time() - psutil.boot_time(),
            "cpu": cpu,
            "temp": degrees,
            "memory": [memory.total - memory.available, memory.total],
            "data": volume("/data") if os.path.ismount("/data") else None,
            "apps": [sum(a["up"] for a in apps), len(apps)],
        }

    @staticmethod
    def address():
        # Choosing a route sends nothing; it only says which address would be used
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe_socket:
            try:
                probe_socket.connect(("192.0.2.1", 9))
                return probe_socket.getsockname()[0]
            except OSError:
                return None

    def sample(self):
        return {
            "host": "spitfire", "address": "192.168.0.201", "uptime": 266400, "cpu": 12.0, "temp": 48,
            "memory": [3.6 * 2**30, 14 * 2**30], "apps": [6, 6],
            "data": {"free": 29.4 * 2**40, "total": 29.9 * 2**40, "percent": 1},
        }

    def render(self, canvas, theme, data):
        if not data:
            canvas.message(self.tr("no_data_card"))
            return
        canvas.title(data["host"].upper())
        canvas.text((canvas.right, canvas.top + 44), time.strftime("%H:%M"), size=46, anchor="rs")
        up, count = data["apps"]
        disk = data["data"]
        columns = [
            ("CPU", "-" if data["cpu"] is None else f"{data['cpu']:.0f}%",
             "" if data["temp"] is None else f"{data['temp']:.0f} °C", canvas.level(data["cpu"], 80, 95)),
            ("Memory", size(data["memory"][0]), f"of {size(data['memory'][1])}",
             canvas.level(100 * data["memory"][0] / data["memory"][1], 85, 95)),
            ("Data free", size(disk["free"]) if disk else "missing", f"of {size(disk['total'])}" if disk else "",
             canvas.level(disk["percent"], 80, 90) if disk else "crit"),
            ("Apps", "All up" if up == count else f"{count - up} down", f"{up} of {count}", "ok" if up == count else "crit"),
        ]
        width = canvas.content_width / 4
        for i, (label, value, under, color) in enumerate(columns):
            x = canvas.left + i * width
            canvas.text((x, canvas.top + 116), label, size=28, color="muted", anchor="ls")
            canvas.text((x, canvas.top + 172), value, size=46, color=color, anchor="ls", max_width=width - 18)
            canvas.text((x, canvas.top + 214), under, size=28, color="muted", anchor="ls", max_width=width - 18)
        canvas.text((canvas.left, canvas.bottom - 14), data["address"] or "no network", size=36, anchor="ls")
        hours = int(data["uptime"] // 3600)
        up_for = f"{hours // 24} days" if hours >= 48 else f"{hours} h"
        canvas.text((canvas.right, canvas.bottom - 14), f"up {up_for}", size=28, color="muted", anchor="rs")


class Storage(Card):
    type_name = "storage-space"
    defaults = {"volumes": {}}
    refresh = 30.0

    def collect(self):
        return {name: volume(path) if os.path.ismount(path) else None for name, path in self.options["volumes"].items()}

    def sample(self):
        shapes = [(29.4 * 2**40, 29.9 * 2**40, 1.6), (190 * 2**30, 220 * 2**30, 14)]
        return {n: dict(zip(("free", "total", "percent"), s)) for n, s in zip(self.options["volumes"], shapes)}

    def alerts(self, data):
        return [f"{n.upper()} {'NOT MOUNTED' if v is None else 'ALMOST FULL'}" for n, v in (data or {}).items() if v is None or v["percent"] >= 90]

    def render(self, canvas, theme, data):
        canvas.title("STORAGE")
        for i, (name, space) in enumerate((data or {}).items()):
            y = canvas.top + 110 + i * 110
            canvas.text((canvas.left, y), name, size=34, anchor="ls")
            if space is None:
                canvas.text((canvas.right, y), "not mounted", size=30, color="crit", anchor="rs")
                continue
            canvas.text((canvas.right, y), f"{size(space['free'])} free of {size(space['total'])}", size=30, color="muted", anchor="rs")
            canvas.bar(canvas.left, y + 14, canvas.content_width, 36, space["percent"], canvas.level(space["percent"], 80, 90))


class Drives(Card):
    type_name = "drives"
    defaults = {"mount": "/data", "health": "/run/drive-health/status.json"}
    refresh = 30.0

    def collect(self):
        return {"drives": all_drives(self.options["mount"], self.options["health"])}

    def sample(self):
        rows = [(f"Drive {i + 1}", t) for i, t in enumerate((36, 37, 37, 38, 36))] + [("NVMe 1", 44), ("NVMe 2", 41)]
        boot = {"name": "Boot", "state": "rw", "temp": 43, "wear": 12, "failing": False}
        return {"drives": [{"name": n, "state": "rw", "temp": t} for n, t in rows] + [boot]}

    @staticmethod
    def problem(row):
        """What is wrong with a drive, in a word or two, or None."""
        if row["state"] not in ("rw", None):
            return row["state"]
        if row.get("failing"):
            return "failing"
        if (row.get("wear") or 0) >= 80:
            return "wearing out"
        return None

    def alerts(self, data):
        rows = (data or {}).get("drives") or []
        return [f"{r['name'].upper()}: {self.problem(r).upper()}" for r in rows if self.problem(r)]

    def render(self, canvas, theme, data):
        canvas.title("DRIVES")
        rows = (data or {}).get("drives")
        if not rows:
            canvas.message("No drive readings")
            return
        failing = sum(self.problem(row) is not None for row in rows)
        if failing:
            summary, color = f"{failing} to check", "crit"
        elif any(row["state"] is None for row in rows):
            summary, color = "Some not read", "warn"
        else:
            summary, color = "All online", "ok"
        canvas.text((canvas.right, canvas.top + 42), summary, size=34, color=color, anchor="rs")
        cells = []
        for row in rows:
            limits = (50, 60) if row["name"].startswith("Drive") else (65, 75)
            label = row["name"] if row.get("wear") is None or row["name"] != "Boot" else f"{row['name']}, {row['wear']}% worn"
            if self.problem(row):
                cells.append((label, self.problem(row), "crit"))
            elif row["temp"] is None:
                cells.append((label, "online" if row["state"] else "no reading", "text"))
            else:
                cells.append((label, f"{row['temp']} °C", "text" if row["temp"] < limits[0] else canvas.level(row["temp"], *limits)))
        grid(canvas, cells, 4)


class Apps(Card):
    type_name = "apps"
    defaults = {"apps": []}

    def collect(self):
        return {"apps": check_apps(self.options["apps"])}

    def sample(self):
        return {"apps": [{"name": a["name"], "up": True} for a in self.options["apps"]]}

    def alerts(self, data):
        return [f"{a['name'].upper()} IS DOWN" for a in (data or {}).get("apps", []) if not a["up"]]

    def render(self, canvas, theme, data):
        canvas.title("APPS")
        rows = sorted((data or {}).get("apps", []), key=lambda a: a["up"])
        grid(canvas, [(a["name"], "Up" if a["up"] else "Down", "ok" if a["up"] else "crit") for a in rows], 3 if len(rows) <= 9 else 4)
