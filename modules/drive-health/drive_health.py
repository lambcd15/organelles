"""Read every drive's health, say when it changes for the worse, and report on it.

drive_health.py check    read the drives, publish their state, alert on new problems
drive_health.py report   the same, then mail the whole table
drive_health.py heat     read only the temperatures, alert on a drive that has become too hot
drive_health.py alerts   the heat alerts so far, with what the fans were doing
drive_health.py show     the same table on the terminal, changing nothing
"""

import html
import json
import os
import pathlib
import shlex
import subprocess
import sys
import tempfile
import time

STATUS = pathlib.Path("/run/drive-health/status.json")
STATE = pathlib.Path("/var/lib/drive-health/state.json")
HOT = pathlib.Path("/var/lib/drive-health/hot.json")
TRAIL = pathlib.Path("/var/lib/drive-health/heat-trail.json")
ALERTS = pathlib.Path("/var/lib/drive-health/heat-alerts.json")
SYSFS = pathlib.Path("/sys/block")
DAY = 86400

WEAR_LIMIT = 80  # percent of the maker's rated writes
# °C, with an alert at each; hard drives are rated to 60, and last longer well under it
HEAT_LIMITS = {"hdd": (45, 60), "ssd": (70,), "nvme": (75,)}
# how far below a limit a drive must cool before reaching it is news again
HEAT_MARGIN = 3
# how much of what came before an alert it tells, and how many alerts are kept
TRAIL_MINUTES, ALERTS_KEPT = 60, 500
# A long test runs monthly, taking up to a week and a half to get round every drive
TEST_DAYS = 45
# how long a drive that has gone stays on the list, in case it was taken out on purpose
MISSING_DAYS = 30
# the span a rate of writing is measured over, and the least that says anything
RATE_DAYS, RATE_LEAST = 30, 5

# ATA attributes that count damage. Replaced sectors and cable errors are only advice: a drive may
# live for years with a few of either, but not with data it cannot read.
REALLOCATED, PENDING, UNCORRECTABLE, CABLE_ERRORS = 5, 197, 198, 199


def smartctl(device, *options):
    """smartctl's own JSON. Its exit status is a set of flags about the drive, not a failure."""
    done = subprocess.run(["smartctl", "--json", *(options or ("-a", "-l", "devstat")), f"/dev/{device}"],
                          capture_output=True, text=True, timeout=120)
    try:
        return json.loads(done.stdout)
    except ValueError:
        return {}


def devices():
    for block in sorted(SYSFS.iterdir()):
        if block.name.startswith(("sd", "nvme")) and (block / "device").exists():
            # a memory stick is not one of the server's drives
            if (block / "removable").read_text().strip() == "0" and "/usb" not in str(block.resolve()):
                yield block.name


def dig(data, *keys):
    for key in keys:
        if not isinstance(data, dict):
            return None
        data = data.get(key)
    return data


def last_long_test(raw, hours):
    """Of the last long test that finished: whether it passed, and how many hours of running ago."""
    for test in dig(raw, "ata_smart_self_test_log", "standard", "table") or []:
        status = dig(test, "status", "value") or 0
        # the top four bits: 0 passed, 1 and 2 were stopped by the host, 15 still runs, the rest failed
        if "Extended" in (dig(test, "type", "string") or "") and status >> 4 not in (1, 2, 15):
            # the log keeps 16 bits of the hour it was
            return status >> 4 == 0, (hours - test.get("lifetime_hours", 0)) % 65536
    for test in dig(raw, "nvme_self_test_log", "table") or []:
        result = dig(test, "self_test_result", "value")
        # 0 passed; 5, 6 and 7 found a fault; anything else stopped it
        if dig(test, "self_test_code", "value") == 2 and result in (0, 5, 6, 7):
            return result == 0, max(0, hours - test.get("power_on_hours", 0))
    return None


def any_failed_test(raw):
    ata = dig(raw, "ata_smart_self_test_log", "standard", "table") or []
    nvme = dig(raw, "nvme_self_test_log", "table") or []
    if ata:
        return (dig(ata[0], "status", "value") or 0) >> 4 in range(3, 9)
    return bool(nvme) and dig(nvme[0], "self_test_result", "value") in (5, 6, 7)


def written(raw):
    units = dig(raw, "nvme_smart_health_information_log", "data_units_written")
    if units is not None:
        return units * 512_000
    for page in dig(raw, "ata_device_statistics", "pages") or []:
        for row in page.get("table", []):
            if row.get("name") == "Logical Sectors Written" and dig(row, "flags", "valid"):
                return row["value"] * (raw.get("logical_block_size") or 512)
    return None


def kind_of(device, raw):
    return "nvme" if device.startswith("nvme") else "hdd" if raw.get("rotation_rate") else "ssd"


def measure(device):
    raw = smartctl(device)
    nvme = raw.get("nvme_smart_health_information_log")
    hours = dig(raw, "power_on_time", "hours")
    return {
        "device": device,
        "model": raw.get("model_name") or "unknown model",
        "serial": raw.get("serial_number") or device,
        "bytes": dig(raw, "user_capacity", "bytes"),
        "kind": kind_of(device, raw),
        "readable": nvme is not None or "ata_smart_attributes" in raw,
        "passed": dig(raw, "smart_status", "passed"),
        "warning": dig(nvme, "critical_warning") or 0,
        "wear": dig(nvme, "percentage_used"),
        "spare": [dig(nvme, "available_spare"), dig(nvme, "available_spare_threshold")] if nvme else None,
        "media_errors": dig(nvme, "media_errors") or 0,
        "counts": {str(row["id"]): dig(row, "raw", "value") or 0
                   for row in dig(raw, "ata_smart_attributes", "table") or []
                   if row["id"] in (REALLOCATED, PENDING, UNCORRECTABLE, CABLE_ERRORS)},
        "temperature": dig(raw, "temperature", "current"),
        "hours": hours,
        "written": written(raw),
        "tests": bool(dig(raw, "ata_smart_data", "capabilities", "self_tests_supported")
                      or dig(raw, "nvme_optional_admin_commands", "self_test")),
        "long_test": last_long_test(raw, hours or 0),
        "test_failed": any_failed_test(raw),
    }


def several(count, thing):
    return f"{count} {thing}{'' if count == 1 else 's'}"


def problems(drive, before, now):
    """What is wrong, each as (key, serious, sentence). An alert goes out for each new key, so a
    key holds the count wherever a rise is news."""
    if not drive["readable"]:
        return [("unreadable", False, "its health can't be read")]
    count = {int(k): v for k, v in drive["counts"].items()}
    found = []

    def add(when, key, serious, sentence):
        if when:
            found.append((key, serious, sentence))

    add(drive["passed"] is False or drive["warning"], f"failing {drive['warning']}", True,
        "the drive reports that it is failing")
    add(drive["test_failed"], "test", True, "its last self-test failed")
    unread = max(count.get(PENDING, 0), count.get(UNCORRECTABLE, 0))
    add(unread, f"unreadable sectors {unread}", True, f"{several(unread, 'sector')} can't be read")
    add(drive["media_errors"], f"media {drive['media_errors']}", True,
        f"{several(drive['media_errors'], 'error')} reading its own memory")
    moved = count.get(REALLOCATED, 0)
    add(moved, f"reallocated {moved}", False, f"{several(moved, 'damaged sector')} replaced from its spares")
    first_cable = before.get("cable_errors", count.get(CABLE_ERRORS, 0))
    bad_cable = count.get(CABLE_ERRORS, 0) - first_cable
    add(bad_cable > 0, f"cable {bad_cable}", False,
        f"{several(bad_cable, 'transfer error')} since monitoring began; check how it is seated")
    wear = drive["wear"]
    # one alert at the limit, then one for each further 5%
    add(wear is not None and wear >= WEAR_LIMIT, f"wear {(wear or 0) // 5}", False,
        f"it has used {wear}% of its rated life")
    if drive["spare"] and None not in drive["spare"]:
        spare, least = drive["spare"]
        add(spare <= least, "spare", True, f"only {spare}% of its spare memory is left")
    heat = drive["temperature"]
    add(heat is not None and heat >= HEAT_LIMITS[drive["kind"]][0], "heat", False, f"it is at {heat} °C")
    if drive["tests"] and now - before.get("first_seen", now) > TEST_DAYS * DAY:
        test = drive["long_test"]
        add(not test or test[1] > TEST_DAYS * 24, "untested", False,
            f"no full self-test has finished in the last {TEST_DAYS} days")
    return found


def per_day(history, now, drive):
    """Bytes written a day lately, from the oldest reading in the span."""
    span = [(at, total) for at, total in history if now - at <= RATE_DAYS * DAY]
    if drive["written"] is None or not span or now - span[0][0] < RATE_LEAST * DAY:
        return None
    return max(0, drive["written"] - span[0][1]) * DAY / (now - span[0][0])


def years_left(drive, rate):
    """Until the rated life is used up, if it goes on being written as it is now."""
    if not drive["wear"] or drive["wear"] < 3 or not rate or not drive["written"]:
        return None  # too little worn for the rounded figure to say
    return max(0, drive["written"] / drive["wear"] * (100 - drive["wear"])) / rate / 365


def load(path, default):
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return default


def save(path, data, mode):
    partial = path.with_suffix(".partial")
    partial.write_text(json.dumps(data, indent=1))
    partial.chmod(mode)
    partial.replace(path)


def examine(state, now):
    """Every drive as it is, with its problems, and the state to keep for next time."""
    drives, kept = [], {}
    for device in devices():
        try:
            drive = measure(device)
        except (OSError, subprocess.SubprocessError) as error:
            print(f"{device}: {error}", file=sys.stderr)
            continue
        before = state.get(drive["serial"], {})
        history = [row for row in before.get("history", []) if now - row[0] <= 2 * RATE_DAYS * DAY]
        rate = per_day(history, now, drive)
        found = problems(drive, before, now)
        drive.update(found=found, rate=rate, years=years_left(drive, rate),
                     healthy=not any(serious for _, serious, _ in found))
        if drive["written"] is not None and (not history or now - history[-1][0] > DAY / 2):
            history.append([now, drive["written"]])
        kept[drive["serial"]] = {
            "device": device, "model": drive["model"], "kind": drive["kind"], "seen": now,
            "first_seen": before.get("first_seen", now),
            "cable_errors": before.get("cable_errors", drive["counts"].get(str(CABLE_ERRORS), 0)),
            "told": before.get("told", []), "history": history,
        }
        drives.append(drive)
    for serial, before in state.items():
        if serial not in kept and now - before["seen"] <= MISSING_DAYS * DAY:
            kept[serial] = before
            drives.append({
                "device": None, "model": before["model"], "serial": serial, "kind": before["kind"], "bytes": None,
                "wear": None, "temperature": None, "written": None, "hours": None, "rate": None, "years": None,
                "tests": False, "long_test": None, "healthy": False,
                "found": [("missing", True, f"it is missing, last seen {time.strftime('%d %B', time.gmtime(before['seen']))}")],
            })
    return drives, kept


def name(drive):
    return f"{drive['model']} ({drive['device'] or 'gone'}, serial {drive['serial']})"


def notify(subject, text, *options):
    subprocess.run(["notify", *options, subject], input=text, text=True, check=True)


def check(now):
    state = load(STATE, {})
    drives, kept = examine(state, now)
    news = []
    for drive in drives:
        told = kept[drive["serial"]]["told"]
        # an alert passes through ntfy.sh, so it leaves the serial number to the report
        news += [f"{drive['model']} ({drive['device'] or 'gone'}): {text}." for key, _, text in drive["found"]
                 if key not in told and key != "heat"]  # heat() has already said so
        kept[drive["serial"]]["told"] = [key for key, _, _ in drive["found"]]
    save(STATUS, {"updated": int(now), "drives": [{
        "device": d["device"], "model": d["model"], "kind": d["kind"], "healthy": d["healthy"],
        "wear_percent": d["wear"], "temperature": d["temperature"], "written_bytes": d["written"],
        "problems": [text for _, _, text in d["found"]],
    } for d in drives]}, 0o644)
    if news:
        notify(f"{os.uname().nodename}: drive problem", "\n".join(news) + "\n\nRun `sudo drive-health` on the server for every drive and its serial number.\n",
               "--urgent")
    # last, so that an alert which could not be queued is raised again tomorrow
    save(STATE, kept, 0o600)
    return drives


def fan_state():
    """What the fans are at, or None where nothing can tell: an alert goes out all the same."""
    command = os.environ.get("FAN_STATE")
    if not command:
        return None
    try:
        return json.loads(subprocess.run(shlex.split(command), capture_output=True, text=True, timeout=20, check=True).stdout)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"fans: {error}", file=sys.stderr)
        return None


def fan_words(fans):
    return ", ".join(f"{fan['name']} {fan['percent']}%" for fan in fans["fans"]) if fans else "fans unknown"


def heat_story(trail, now):
    """The temperatures and fans at the last reading, then the hour before it."""
    *earlier, last = trail
    fans = last["fans"]
    lines = ["Hard drives: " + ", ".join(f"{name} {degrees} °C" for name, degrees in last["drives"].items())]
    if fans:
        lines.append(f"Board {fans['board']} °C, processor {fans['processor']} °C")
        lines += [f"{fan['name']}: {fan['rpm']} rpm at {fan['percent']}%, set by the {fan['by']}" for fan in fans["fans"]]
    else:
        lines.append("The fans' speeds couldn't be read.")
    if earlier:
        lines += ["", "Before that, the hottest hard drive and the fans:"]
        lines += [f"{round((now - row['at']) / 60)} min earlier: {max(row['drives'].values(), default='?')} °C, {fan_words(row['fans'])}"
                  for row in reversed(earlier)]
    return "\n".join(lines)


def heat(now):
    """Alert once for each limit a drive reaches, until it has cooled again."""
    before, hot, news, disks = load(HOT, {}), {}, [], {}
    for device in devices():
        try:
            raw = smartctl(device, "-i", "-A")
        except (OSError, subprocess.SubprocessError) as error:
            print(f"{device}: {error}", file=sys.stderr)
            raw = {}
        degrees = dig(raw, "temperature", "current")
        serial = raw.get("serial_number") or device
        if degrees is None:
            continue
        if kind_of(device, raw) == "hdd":
            disks[device] = degrees
        limits = HEAT_LIMITS[kind_of(device, raw)]
        told = before.get(serial, 0)
        reached = max((n for n in limits if degrees >= n or (n <= told and degrees > n - HEAT_MARGIN)), default=0)
        if reached > told:
            news.append(f"{raw.get('model_name') or 'unknown model'} ({device}): it is at {degrees} °C.")
        if reached:
            hot[serial] = reached
    trail = [row for row in load(TRAIL, []) if 0 < now - row["at"] <= (TRAIL_MINUTES + 5) * 60]
    trail.append({"at": now, "drives": disks, "fans": fan_state()})
    save(TRAIL, trail, 0o600)
    if news:
        story = "\n".join(news) + "\n\n" + heat_story(trail, now)
        save(ALERTS, (load(ALERTS, []) + [{"at": now, "text": story}])[-ALERTS_KEPT:], 0o600)
        notify(f"{os.uname().nodename}: drive too hot", story + "\n\nCheck that the fans turn and the vents are clear. "
               "Run `sudo drive-health` on the server for every drive.\n", "--urgent")
    save(HOT, hot, 0o600)


def alerts():
    kept = load(ALERTS, [])
    for alert in kept:
        print(time.strftime("%d %B %Y, %H:%M %Z", time.localtime(alert["at"])) + "\n" + alert["text"] + "\n")
    if not kept:
        print("no heat alerts yet")


def amount(value):
    if value is None:
        return "-"
    for unit in ("B", "kB", "MB", "GB", "TB"):
        if value < 1000 or unit == "TB":
            return f"{value:.0f} {unit}" if value >= 10 or unit == "B" else f"{value:.1f} {unit}"
        value /= 1000


def test_words(drive):
    if not drive["tests"]:
        return "not supported" if drive["device"] else "-"
    if not drive["long_test"]:
        return "none yet"
    passed, hours = drive["long_test"]
    return f"{'passed' if passed else 'FAILED'}, {hours // 24} days ago"


HEADINGS = ["Drive", "Serial", "State", "Wear", "Written", "Per day", "Life left", "Temp", "Running", "Full test"]


def cells(drive):
    return [
        f"{drive['device'] or 'gone'} {drive['model']}",
        drive["serial"],
        "FAILING" if not drive["healthy"] else "check" if drive["found"] else "good",
        "-" if drive["wear"] is None else f"{drive['wear']}%",
        amount(drive["written"]),
        amount(drive["rate"]),
        "-" if drive["years"] is None else "over 20 years" if drive["years"] > 20 else f"{drive['years']:.1f} years",
        "-" if drive["temperature"] is None else f"{drive['temperature']} °C",
        "-" if drive["hours"] is None else f"{drive['hours'] / 8766:.1f} years",
        test_words(drive),
    ]


NOTES = ("Wear is how much of its rated writes an SSD has used; hard drives have no such figure. "
         "Per day is the average over the last month, and life left assumes that carries on. "
         "Both need a few days of readings first.")


def summary(drives):
    bad = [d for d in drives if d["found"]]
    if not drives:
        return "no drives could be read"
    return f"{len(bad)} of {len(drives)} drives {'needs' if len(bad) == 1 else 'need'} a look" if bad else f"all {len(drives)} drives are healthy"


def as_text(drives):
    rows = [HEADINGS] + [cells(d) for d in drives]
    widths = [max(len(row[i]) for row in rows) for i in range(len(HEADINGS))]
    lines = ["  ".join(cell.ljust(width) for cell, width in zip(row, widths)).rstrip() for row in rows]
    wrong = [f"- {name(d)}: {text}." for d in drives for _, _, text in d["found"]]
    return "\n".join([summary(drives).capitalize() + ".", ""] + wrong + ([""] if wrong else []) + lines + ["", NOTES, ""])


def as_html(drives):
    cell = "padding:6px 12px 6px 0;text-align:left;border-bottom:1px solid #ddd;white-space:nowrap"
    colors = {"good": "#1a7f37", "check": "#9a6700", "FAILING": "#cf222e"}
    body = "".join("<tr>" + "".join(
        f'<td style="{cell}{";font-weight:bold;color:" + colors[text] if text in colors else ""}">{html.escape(text)}</td>'
        for text in cells(d)) + "</tr>" for d in drives)
    wrong = "".join(f"<li>{html.escape(name(d))}: {html.escape(text)}.</li>" for d in drives for _, _, text in d["found"])
    return (
        '<div style="font-family:sans-serif;font-size:14px">'
        f"<p><b>{html.escape(summary(drives).capitalize())}.</b></p>{f'<ul>{wrong}</ul>' if wrong else ''}"
        '<table style="border-collapse:collapse;font-size:13px"><tr>'
        + "".join(f'<th style="{cell}">{h}</th>' for h in HEADINGS)
        + f'</tr>{body}</table><p style="color:#666;font-size:12px">{NOTES}</p></div>')


def report(now):
    drives = check(now)
    with tempfile.NamedTemporaryFile("w", suffix=".html") as page:
        page.write(as_html(drives))
        page.flush()
        notify(f"{os.uname().nodename}: {summary(drives)}", as_text(drives), "--html", page.name)


def main():
    command = sys.argv[1] if len(sys.argv) > 1 else "show"
    now = time.time()
    if command == "check":
        check(now)
    elif command == "heat":
        heat(now)
    elif command == "alerts":
        alerts()
    elif command == "report":
        report(now)
    elif command == "show":
        print(as_text(examine(load(STATE, {}), now)[0]), end="")
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
