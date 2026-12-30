"""Adds an import to the shared folder without repeating any file that is there already.

  once.py add NAME      what drive-import does for a drive imported with --once
  once.py knows NAME    succeeds if that drive was imported so before
  once.py whole FOLDER  puts back what was left out of a folder, which takes no more space

Every file left out is listed in the note, with where its one copy is.
"""

import fcntl
import os
import shutil
import sqlite3
import stat
import sys
from pathlib import Path

from blake3 import blake3

STORE, SHARED, INDEX = (os.fsencode(os.environ[v]) for v in ("STORE", "SHARED", "INDEX"))
NOTE = b"Repeated files.txt"
OWNER = os.environ.get("OWNER", "sftpgo:users").split(":")
FICLONE = 0x40049409
STAGED = os.path.join(STORE, b".staging-file")


def show(path):
    return path.decode(errors="backslashreplace").replace("\n", "\\n")


def digest(path):
    return blake3(max_threads=4).update_mmap(os.fsdecode(path)).digest()


def blob(hash):
    return os.path.join(STORE, b"content", hash.hex()[:2].encode(), hash.hex().encode())


def identity(info):
    """Stays the same when a file is renamed or moved, and changes when it is edited."""
    return info.st_ino, info.st_size, info.st_mtime_ns


def clone(source, target):
    """Copies a file by sharing its space, and fails where that is not possible."""
    with open(source, "rb") as read, open(target, "wb") as write:
        fcntl.ioctl(write, FICLONE, read.fileno())


def connect():
    os.makedirs(INDEX, mode=0o700, exist_ok=True)
    db = sqlite3.connect(os.path.join(os.fsdecode(INDEX), "index.sqlite"))
    db.executescript("""
        -- Files in the shared folder whose content is known. blob is the inode in the store that
        -- they share their space with.
        CREATE TABLE IF NOT EXISTS known (
            ino INTEGER, size INTEGER, mtime INTEGER, hash BLOB NOT NULL, blob INTEGER,
            PRIMARY KEY (ino, size, mtime));
        -- Every place a file was found on a drive, as DRIVE/PATH
        CREATE TABLE IF NOT EXISTS places (
            path BLOB PRIMARY KEY, hash BLOB NOT NULL, mtime INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS by_hash ON places (hash);
    """)
    return db


def survey(db, sizes):
    """Where each known content is in the shared folder. Reads files that are not known yet, but
    only if they have one of the sizes, as no other can be a repeat."""
    known = {row[:3]: row[3:] for row in db.execute("SELECT ino, size, mtime, hash, blob FROM known")}
    seen, here = {}, {}
    for folder, _, names in os.walk(SHARED):
        for name in names:
            path = os.path.join(folder, name)
            if path == os.path.join(SHARED, NOTE):
                continue
            try:
                info = os.lstat(path)
                if not stat.S_ISREG(info.st_mode) or not info.st_size:
                    continue
                entry = known.get(identity(info))
                if entry is None and info.st_size in sizes:
                    entry = digest(path), None
                    if identity(os.lstat(path)) != identity(info):
                        continue  # being written
            except FileNotFoundError:
                continue
            if entry:
                seen[identity(info)] = entry
                here.setdefault(entry[0], []).append((os.path.relpath(path, SHARED), identity(info), entry[1]))
    with db:
        db.execute("DELETE FROM known")
        db.executemany("INSERT INTO known VALUES (?, ?, ?, ?, ?)", (k + v for k, v in seen.items()))
    for copies in here.values():
        copies.sort(key=lambda copy: (len(copy[0]), copy[0]))
    return here


def own(path, mode):
    shutil.chown(path, *OWNER)
    os.chmod(path, mode)


def make_folders(relative):
    """Makes the folders that hold a file. People can put links in the shared folder, which must not
    lead this out of it."""
    path = SHARED
    for part in os.path.dirname(relative).split(b"/"):
        path = os.path.join(path, part)
        try:
            os.mkdir(path)
            own(path, 0o770)
        except FileExistsError:
            if not stat.S_ISDIR(os.lstat(path).st_mode):
                sys.exit(f"{show(path)} is in the way of a folder with that name.")


def place(db, source, relative, hash, mtime):
    """Adds one file, whole or not at all. Leaves alone what is there already."""
    make_folders(relative)
    target = os.path.join(SHARED, relative)
    if os.path.lexists(target):
        return None
    Path(os.fsdecode(STAGED)).unlink(missing_ok=True)
    clone(source, STAGED)
    own(STAGED, 0o660)
    os.utime(STAGED, ns=(mtime, mtime))
    info = os.lstat(STAGED)
    try:
        os.link(STAGED, target)
    except FileExistsError:
        return None
    finally:
        os.unlink(STAGED)
    if info.st_size:
        db.execute("INSERT OR REPLACE INTO known VALUES (?, ?, ?, ?, ?)", identity(info) + (hash, os.stat(source).st_ino))
    return relative, identity(info), os.stat(source).st_ino


def share_space(db, hash, copy):
    """The store just gained its own copy of a file that the shared folder had. Makes the two one."""
    relative, known_as, _ = copy
    kept, stored = os.path.join(SHARED, relative), blob(hash)
    info = os.stat(stored)
    if not stat.S_ISREG(os.lstat(kept).st_mode):
        return
    clone(kept, STAGED)
    if digest(STAGED) != hash:
        os.unlink(STAGED)
        return
    os.chown(STAGED, info.st_uid, info.st_gid)
    os.chmod(STAGED, stat.S_IMODE(info.st_mode))
    os.utime(STAGED, ns=(info.st_mtime_ns, info.st_mtime_ns))
    os.replace(STAGED, stored)
    db.execute("UPDATE known SET blob = ? WHERE ino = ? AND size = ? AND mtime = ?", (os.stat(stored).st_ino,) + known_as)


def write_note(db, here):
    repeated, gone = [], []
    groups = {}
    for path, hash in db.execute("SELECT path, hash FROM places ORDER BY path"):
        groups.setdefault(hash, []).append(path)
    for hash, places in groups.items():
        copies = [copy[0] for copy in here.get(hash, [])]
        others = [path for path in places if path not in copies]
        if copies and others:
            repeated.append((copies, others))
        elif not copies and len(places) > 1:
            gone.append(places)
    repeated.sort()
    gone.sort()
    lines = [
        "The files that were found in more than one place, each kept once in this folder.",
        "Every place starts with the name the drive was imported under.",
        "This list is written again by each import, so changes made to it are lost.",
        "",
    ]
    for copies, others in repeated:
        lines += [f"KEPT  {show(path)}" for path in copies]
        lines += [f"      also at  {show(path)}" for path in others] + [""]
    if gone:
        lines += ["", "These were kept once too, but have since been changed or deleted here.", ""]
        for places in gone:
            lines += [f"GONE  {show(path)}" for path in places] + [""]
    with open(STAGED, "w", encoding="utf-8") as note:
        note.write("\n".join(lines))
    own(STAGED, 0o660)
    os.replace(STAGED, os.path.join(SHARED, NOTE))


def add(db, name):
    tree = os.path.join(STORE, name)
    files = []
    for folder, _, names in os.walk(tree):
        for file in names:
            path = os.path.join(folder, file)
            hash = bytes.fromhex(os.path.basename(os.readlink(path)).decode())
            files.append((os.path.relpath(path, STORE), hash, os.stat(path).st_size, os.lstat(path).st_mtime_ns))
    # The shortest name is kept, which is "photo.jpg" rather than "Backup/photo (1).jpg"
    files.sort(key=lambda file: (len(file[0]), file[0]))
    here = survey(db, {file[2] for file in files})
    # Listed before anything is left out
    with db:
        db.executemany("INSERT OR REPLACE INTO places VALUES (?, ?, ?)", ((f[0], f[1], f[3]) for f in files if f[2]))
    added, repeats, kept = 0, 0, []
    for relative, hash, size, mtime in files:
        if size and hash in here:
            if relative not in (copy[0] for copy in here[hash]):
                repeats += 1
            stored = os.stat(blob(hash)).st_ino
            if all(copy[2] != stored for copy in here[hash]):
                share_space(db, hash, here[hash][0])
                here[hash][0] = here[hash][0][:2] + (os.stat(blob(hash)).st_ino,)
        elif copy := place(db, blob(hash), relative, hash, mtime):
            added += 1
            if size:
                here[hash] = [copy]
        elif size:
            kept.append(relative)
        if added % 1000 == 999:
            db.commit()
    db.commit()
    write_note(db, here)
    print(f"{added} files added. {repeats} left out because the shared folder has them already, all listed in \"{NOTE.decode()}\".")
    if kept:
        print(f"{len(kept)} not added, because the shared folder has a different file at the same place:")
        print("\n".join([f"  {show(path)}" for path in kept[:20]] + ["  ..."] * (len(kept) > 20)))


def whole(db, folder):
    wanted = os.path.normpath(os.fsencode(folder).strip(b"/"))
    rows = [row for row in db.execute("SELECT path, hash, mtime FROM places ORDER BY path")
            if row[0] == wanted or row[0].startswith(wanted + b"/")]
    if not rows:
        sys.exit(f"No drive imported with --once had \"{folder}\". Give it as DRIVE/FOLDER, as in \"{NOTE.decode()}\".")
    here = survey(db, set())
    added, missing = 0, []
    for relative, hash, mtime in rows:
        if os.path.lexists(os.path.join(SHARED, relative)):
            continue
        source = blob(hash)
        if not os.path.exists(source):
            if hash not in here:
                missing.append(relative)
                continue
            source = os.path.join(SHARED, here[hash][0][0])
        if copy := place(db, source, relative, hash, mtime):
            added += 1
            here.setdefault(hash, []).append(copy)
    db.commit()
    write_note(db, here)
    print(f"{added} files put back in \"{folder}\", which now has all {len(rows) - len(missing)} it had on the drive.")
    if missing:
        sys.exit("\n".join(["These are no longer on this server:"] + [f"  {show(path)}" for path in missing]))


def main():
    os.umask(0o007)
    match sys.argv[1:]:
        case ["knows", name]:
            if not os.path.exists(os.path.join(INDEX, b"index.sqlite")):
                sys.exit(1)
            prefix = os.fsencode(name) + b"/"
            sys.exit(not connect().execute("SELECT 1 FROM places WHERE substr(path, 1, ?) = ? LIMIT 1", (len(prefix), prefix)).fetchone())
        case ["add", name]:
            add(connect(), os.fsencode(name))
        case ["whole", folder]:
            whole(connect(), folder)
        case _:
            sys.exit(__doc__)


main()
