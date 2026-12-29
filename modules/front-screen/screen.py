"""Stands in for asterctl, to spare the panel.

    screen.py ASTERCTL FROM UNTIL BRIGHTNESS [asterctl arguments]

Each picture is darkened to BRIGHTNESS percent and moved a few pixels from the last,
so no edge stays in one place, and outside FROM to UNTIL the panel is switched off instead of drawn on.
Anything but a picture goes to asterctl untouched.
"""

import os
import subprocess
import sys
import tempfile
import time

from PIL import Image

# Room to move that no page's text reaches: the pages keep clear side margins
SHIFTS = [(0, 0), (4, 3), (-4, 6), (6, 6), (-6, 3), (2, 8), (-2, 1), (5, 0), (-5, 8)]
# one step for each loop of pages, about
STEP_SECONDS = 40


def lit(now, start, end):
    """Whether the panel should be on: times as HH:MM, a span that may cross midnight."""
    if start == end:
        return True
    return start <= now < end if start < end else now >= start or now < end


def shifted(image, offset):
    """The picture moved by offset, the strip it leaves showing the picture's own edge."""
    moved = image.copy()
    moved.paste(image, offset)
    return moved


def darkened(image, percent):
    """The picture with every colour scaled alike, so contrast holds."""
    return image.point([round(level * percent / 100) for level in range(256)] * 3)


def main(asterctl, start, end, brightness, *args):
    if "--image" not in args:
        return subprocess.call([asterctl, *args])
    at = args.index("--image")
    target = args[:at]
    dark = os.path.join(tempfile.gettempdir(), "front-screen-dark")
    if not lit(time.strftime("%H:%M"), start, end):
        if os.path.exists(dark):
            return 0
        status = subprocess.call([asterctl, *target, "--off"])
        if status == 0:
            open(dark, "w").close()
        return status
    if os.path.exists(dark):
        os.remove(dark)
    path = args[at + 1]
    offset = SHIFTS[int(time.time() // STEP_SECONDS) % len(SHIFTS)]
    # beside the original, in the private directory the pages are drawn in
    moved = os.path.join(os.path.dirname(path), "shifted.png")
    with Image.open(path) as image:
        darkened(shifted(image.convert("RGB"), offset), int(brightness)).save(moved)
    # asterctl switches the panel on before it draws
    return subprocess.call([asterctl, *target, "--image", moved, *args[at + 2:]])


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
