"""Make radar.gif of the last hour's rain radar from the Bureau of Meteorology's public files.

RADAR_FILE names the radar, as the number of its images: IDR71 is Sydney's, then 1, 2, 3 or 4 for
512, 256, 128 or 64 km around it. Pictures already fetched are kept in RADAR_DIR, and only new
ones are asked for.
"""
import ftplib
import os
import pathlib
import re
import sys
import time

from PIL import Image

HOST = os.environ.get("RADAR_HOST", "ftp.bom.gov.au")
PORT = int(os.environ.get("RADAR_PORT", "21"))
FRAMES = 10
MAP_DAYS = 7
BELOW = ["background", "topography"]
ABOVE = ["range", "locations"]
LEGEND = "IDR.legend.0.png"  # the colour scale below the map, which its guide leaves out


def fetch(ftp, remote, local):
    """Write it beside its place, so that a broken download leaves nothing behind."""
    partial = local.with_suffix(".partial")
    with open(partial, "wb") as out:
        ftp.retrbinary(f"RETR {remote}", out.write)
    with Image.open(partial) as image:
        image.verify()
    partial.replace(local)


def fetch_map(ftp, local):
    if not local.exists() or time.time() - local.stat().st_mtime > MAP_DAYS * 86400:
        fetch(ftp, f"/anon/gen/radar_transparencies/{local.name}", local)


def update(radar, cache):
    with ftplib.FTP(timeout=30) as ftp:
        ftp.connect(HOST, PORT)
        ftp.login()
        for layer in BELOW + ABOVE:
            fetch_map(ftp, cache / f"{radar}.{layer}.png")
        try:
            fetch_map(ftp, cache / LEGEND)
        except ftplib.error_perm:
            pass
        ftp.cwd("/anon/gen/radar")
        named = re.compile(re.escape(radar) + r"\.T\.\d{12}\.png")
        names = sorted(name for name in ftp.nlst() if named.fullmatch(name))[-FRAMES:]
        for name in names:
            if not (cache / name).exists():
                fetch(ftp, name, cache / name)
    if not names:
        raise FileNotFoundError("it has no pictures of this radar")
    wanted = {LEGEND, *names, *(f"{radar}.{layer}.png" for layer in BELOW + ABOVE)}
    for old in cache.glob("IDR*.png"):
        if old.name not in wanted:
            old.unlink()
    return names


def draw(radar, cache, names, output):
    def layer(name):
        return Image.open(cache / name).convert("RGBA")

    below = [layer(LEGEND)] if (cache / LEGEND).exists() else []
    below += [layer(f"{radar}.{name}.png") for name in BELOW]
    above = [layer(f"{radar}.{name}.png") for name in ABOVE]
    frames = []
    for name in names:
        rain = layer(name)
        frame = Image.new("RGBA", rain.size, "white")
        for image in below + [rain] + above:
            frame.alpha_composite(image.crop((0, 0, *rain.size)))
        frames.append(frame.convert("RGB").quantize(128, dither=Image.Dither.NONE))
    partial = output.with_suffix(".partial")
    frames[0].save(partial, format="GIF", save_all=True, append_images=frames[1:], loop=0,
                   duration=[400] * (len(frames) - 1) + [2000])
    partial.replace(output)


def main():
    radar = pathlib.Path(os.environ["RADAR_FILE"]).read_text().strip()
    if not re.fullmatch(r"IDR\d{2}[1-4]", radar):
        sys.exit("The radar should be IDR and three digits, such as IDR713")
    folder = pathlib.Path(os.environ["RADAR_DIR"])
    cache = folder / "cache"
    cache.mkdir(exist_ok=True)
    try:
        names = update(radar, cache)
    except (*ftplib.all_errors, SyntaxError) as problem:
        # The last picture stays, and the next run tries again
        print(f"<4>Could not fetch the radar: {problem}", file=sys.stderr)
        return
    output = folder / "radar.gif"
    newest = folder / "newest"
    if output.exists() and newest.exists() and newest.read_text() == names[-1]:
        return
    draw(radar, cache, names, output)
    newest.write_text(names[-1])


main()
