"""Turn case fans by the hottest hard drive, which the firmware doesn't look at.

fan_control.py SETTINGS run       follow the profile until stopped
fan_control.py SETTINGS release   give the fans back to the firmware
fan_control.py SETTINGS show      the temperatures, the fans, and what the profile asks for
fan_control.py SETTINGS json      what they are at, for a heat alert to repeat
"""

import glob
import json
import os
import pathlib
import socket
import sys
import time

HWMON = "/sys/class/hwmon"
EVERY = 10  # seconds
RAMP_DOWN = 2  # percent at a time, so that the fans don't hunt; up is at once
FIRMWARE = 2  # a fan's mode; set by hand it reads 1, or 0 at full speed
BELIEVABLE = range(1, 120)  # °C; an unconnected sensor reads far outside


def chips(*names):
    for path in sorted(glob.glob(f"{HWMON}/hwmon*")):
        if (pathlib.Path(path) / "name").read_text().strip() in names:
            yield pathlib.Path(path)


def hottest(*names):
    """Of all the sensors of these chips, or None if none can be read."""
    found = []
    for chip in chips(*names):
        for sensor in chip.glob("temp*_input"):
            try:
                degrees = int(sensor.read_text()) // 1000
            except (OSError, ValueError):
                continue
            if degrees in BELIEVABLE:
                found.append(degrees)
    return max(found, default=None)


def speed(profile, degrees):
    """Percent at a temperature: straight lines between the points, level beyond them."""
    if degrees <= profile[0][0]:
        return profile[0][1]
    for (low, slow), (high, fast) in zip(profile, profile[1:]):
        if degrees <= high:
            return round(slow + (fast - slow) * (degrees - low) / (high - low))
    return profile[-1][1]


def temperatures(settings):
    return {"drives": hottest("drivetemp"), "board": hottest(settings["chip"]), "processor": hottest("k10temp", "coretemp")}


def wanted(settings, fan, heat):
    """What whichever part most needs air asks for."""
    return max(speed(fan["profile"], heat["drives"]), speed(settings["board"], heat["board"]),
               speed(settings["processor"], heat["processor"]))


def fan_chip(settings):
    chip = next(chips(settings["chip"]), None)
    if chip is None:
        sys.exit(f"no {settings['chip']} fan chip; is its driver loaded?")
    return chip


def release(settings):
    chip = fan_chip(settings)
    for fan in settings["fans"].values():
        (chip / f"pwm{fan['channel']}_enable").write_text(str(FIRMWARE))


def turn(chip, channel, percent):
    mode = chip / f"pwm{channel}_enable"
    if mode.read_text().strip() != "1":
        mode.write_text("1")
    (chip / f"pwm{channel}").write_text(str(round(percent * 255 / 100)))


def publish(settings, targets, state):
    """For the systems page, which counts a file left alone for ten minutes as a fault."""
    lines = [f'machine_fan_control{{state="{state}"}} 1']
    for name, fan in settings["fans"].items():
        labels = f'fan="{settings["chip"]} fan{fan["channel"]}",position="{name}"'
        if name in targets:
            lines.append(f"machine_fan_target_percent{{{labels}}} {targets[name]}")
        lines += [f'machine_fan_profile_percent{{{labels},celsius="{degrees}"}} {percent}' for degrees, percent in fan["profile"]]
    output = pathlib.Path(settings["readings"])
    partial = output.with_suffix(".partial")
    partial.write_text("\n".join(sorted(lines)) + "\n")
    partial.chmod(0o644)
    partial.replace(output)


def tell_systemd(message):
    address = os.environ.get("NOTIFY_SOCKET")
    if address:
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sock:
            sock.sendto(message.encode(), address.replace("@", "\0", 1))


def step(settings, chip, targets):
    """One look at the temperatures. The new speeds, or none where the firmware has the fans."""
    heat = temperatures(settings)
    if None in heat.values():
        release(settings)
        if targets != {}:
            print("can't read " + ", ".join(part for part, degrees in heat.items() if degrees is None) + "; the firmware has the fans")
        publish(settings, {}, "Firmware, a sensor can't be read")
        return {}
    new = {}
    for name, fan in settings["fans"].items():
        want = wanted(settings, fan, heat)
        new[name] = max(want, (targets or {}).get(name, 0) - RAMP_DOWN)
        turn(chip, fan["channel"], new[name])
        if abs(new[name] - (targets or {}).get(name, 0)) >= 10:
            print(f"{name} {new[name]}% (" + ", ".join(f"{part} {degrees} °C" for part, degrees in heat.items()) + ")")
    publish(settings, new, "Following the drives")
    return new


def run(settings):
    chip, targets = fan_chip(settings), None
    while True:
        targets = step(settings, chip, targets)
        sys.stdout.flush()
        tell_systemd("READY=1\nWATCHDOG=1")
        time.sleep(EVERY)


def show(settings):
    chip, heat = fan_chip(settings), temperatures(settings)
    for part, degrees in heat.items():
        print(f"{part:<12} {'?' if degrees is None else degrees} °C")
    for name, fan in settings["fans"].items():
        at = {key: int((chip / file.format(fan["channel"])).read_text())
              for key, file in {"rpm": "fan{}_input", "pwm": "pwm{}", "mode": "pwm{}_enable"}.items()}
        asks = "?" if None in heat.values() else f"{wanted(settings, fan, heat)}%"
        print(f"{name:<12} {at['rpm']} rpm at {round(at['pwm'] / 2.55)}%, profile asks for {asks}, "
              f"set by {'the firmware' if at['mode'] == FIRMWARE else 'the profile'}")
        print(" " * 13 + "  ".join(f"{degrees} °C: {percent}%" for degrees, percent in fan["profile"]))


def state(settings):
    chip, heat = fan_chip(settings), temperatures(settings)
    names = {str(fan["channel"]): name for name, fan in settings["fans"].items()}
    fans = []
    for sensor in sorted(chip.glob("fan*_input")):
        channel = sensor.name[3:-6]
        rpm = int(sensor.read_text())
        if rpm or channel in names:
            fans.append({
                "name": names.get(channel, f"Fan {channel}"), "rpm": rpm,
                "percent": round(int((chip / f"pwm{channel}").read_text()) / 2.55),
                "by": "BIOS" if int((chip / f"pwm{channel}_enable").read_text()) == FIRMWARE else "profile",
            })
    print(json.dumps({"board": heat["board"], "processor": heat["processor"], "fans": fans}))


if __name__ == "__main__":
    {"run": run, "release": release, "show": show, "json": state}[sys.argv[2]](json.loads(pathlib.Path(sys.argv[1]).read_text()))
