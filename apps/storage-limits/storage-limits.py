"""What each person stores in Immich and SFTPGo, and a form to change their limits.

SFTPGo's event hook says who adds each file to the shared folder; the folder itself says what is
there now and how big it is, so a missed event costs only a name, never the total.
"""

import base64
import html
import json
import os
import re
import sqlite3
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ENV = os.environ
TB = 1024 ** 4
CACHE_SECONDS = 300
SHARED = ENV["SHARED_DIR"].rstrip("/")
HOME = ENV["HOME_DIR"].rstrip("/")
ALBUM = ENV.get("SHARED_ALBUM", "Shared")
NO_PROXY = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class Problem(Exception):
    """Something to tell whoever is looking at the page"""


def request(app, method, url, headers, body=None):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(url, data, {"Content-Type": "application/json", **headers}, method=method)
    try:
        with NO_PROXY.open(req, timeout=30) as reply:
            return json.loads(reply.read() or b"null")
    except urllib.error.HTTPError as error:
        reason = {401: "it refused the sign-in", 403: "the sign-in lacks a permission"}
        raise Problem(f"{app}: {reason.get(error.code, f'it answered with error {error.code}')}") from error
    except (OSError, ValueError) as error:
        raise Problem(f"{app}: no answer, it may be starting") from error


def read_secret(variable):
    with open(ENV[variable], encoding="utf-8") as file:
        return file.read().strip()


# -- The two apps --

class Files:
    name = "Storage app"

    def call(self, method, path, body=None):
        login = base64.b64encode(f"admin:{read_secret('SFTPGO_PASSWORD_FILE')}".encode()).decode()
        base = ENV["SFTPGO_URL"] + "/api/v2"
        token = request(self.name, "GET", base + "/token", {"Authorization": f"Basic {login}"})["access_token"]
        return request(self.name, method, base + path, {"Authorization": f"Bearer {token}"}, body)

    def users(self):
        found = []
        while True:
            page = self.call("GET", f"/users?limit=500&offset={len(found)}")
            found += page
            if len(page) < 500:
                return found

    def set_limit(self, username, size):
        path = "/users/" + urllib.parse.quote(username, safe="")
        user = self.call("GET", path)
        user["quota_size"] = size or 0
        self.call("PUT", path, user)


class Photos:
    name = "Photos app"

    def call(self, method, path, body=None):
        return request(self.name, method, ENV["IMMICH_URL"] + "/api" + path,
                       {"x-api-key": read_secret("IMMICH_KEY_FILE")}, body)

    def users(self):
        return self.call("GET", "/admin/users")

    def set_limit(self, user_id, size):
        self.call("PATCH", f"/admin/users/{user_id}", {"quotaSizeInBytes": size})

    def shared(self):
        """Bytes in the shared album by owner, or None if the key's account cannot see one"""
        albums = [album for album in self.call("GET", "/albums?name=" + urllib.parse.quote(ALBUM))
                  if album["albumName"] == ALBUM and album["shared"]]
        if not albums:
            return None
        sizes, page = {}, 1
        while page:
            found = self.call("POST", "/search/metadata", {
                "albumIds": [max(albums, key=lambda album: album["assetCount"])["id"]],
                "withExif": True, "size": 1000, "page": page})["assets"]
            for asset in found["items"]:
                size = (asset.get("exifInfo") or {}).get("fileSizeInByte") or 0
                sizes[asset["ownerId"]] = sizes.get(asset["ownerId"], 0) + size
            page = int(found["nextPage"]) if found["nextPage"] else None
        return sizes


# -- Who added what to the shared folder --

def inside(path):
    return path.startswith(SHARED + "/")


def walk(path):
    """Every file at or under a path, with its size"""
    if os.path.isfile(path) and not os.path.islink(path):
        yield path, os.path.getsize(path)
        return
    for folder, _, names in os.walk(path):
        for name in names:
            file = os.path.join(folder, name)
            try:
                if not os.path.islink(file):
                    yield file, os.path.getsize(file)
            except FileNotFoundError:
                pass


class Ledger:
    def __init__(self, file):
        self.lock = threading.Lock()
        self.db = sqlite3.connect(file, check_same_thread=False)
        self.db.execute("CREATE TABLE IF NOT EXISTS added (path TEXT PRIMARY KEY, username TEXT NOT NULL)")
        self.db.commit()
        # Events are sent side by side, so an upload's can arrive after its file was renamed
        self.moves = []

    def credit(self, path, username):
        self.db.execute("INSERT OR REPLACE INTO added VALUES (?, ?)", (path, username))

    def under(self, path):
        rows = self.db.execute("SELECT path, username FROM added WHERE path = ? OR substr(path, 1, ?) = ?",
                               (path, len(path) + 1, path + "/"))
        return rows.fetchall()

    def event(self, event):
        action, username = event["action"], event["username"]
        path, target = event.get("path") or "", event.get("target_path") or ""
        if event.get("status") != 1:
            return
        with self.lock, self.db:
            if action == "upload" and inside(path):
                for source, moved_to, when in self.moves:
                    if when > event["timestamp"] and (path == source or path.startswith(source + "/")):
                        path = moved_to + path[len(source):]
                if inside(path):
                    self.credit(path, username)
            elif action == "copy" and inside(target):
                for file, _ in walk(target):
                    self.credit(file, username)
            elif action == "delete" and inside(path):
                # it may have been replaced since
                if not os.path.exists(path):
                    self.db.execute("DELETE FROM added WHERE path = ?", (path,))
            elif action == "rename":
                now = time.time_ns()
                self.moves = [move for move in self.moves if move[2] > now - 600 * 10 ** 9]
                self.moves.append((path, target, event["timestamp"]))
                if inside(path):
                    # whoever added it still did
                    moved = self.under(path)
                    self.db.executemany("DELETE FROM added WHERE path = ?", [(file,) for file, _ in moved])
                    if inside(target):
                        self.db.execute("DELETE FROM added WHERE path = ?", (target,))
                        for file, owner in moved:
                            self.credit(target + file[len(path):], owner)
                elif inside(target):
                    for file, _ in walk(target):
                        self.credit(file, username)

    def totals(self):
        """Bytes in the shared folder by who added them, under None where that is not known"""
        with self.lock:
            owners = dict(self.db.execute("SELECT path, username FROM added"))
        sizes = {}
        for file, size in walk(SHARED):
            owner = owners.get(file)
            sizes[owner] = sizes.get(owner, 0) + size
        return sizes


files, photos = Files(), Photos()
ledger = None


# -- Everyone, from both apps --

cache = {"at": 0, "state": None}
cache_lock = threading.Lock()


def gather():
    problems, people = [], {}

    def attempt(default, function):
        try:
            return function()
        except Problem as problem:
            if str(problem) not in problems:
                problems.append(str(problem))
            return default

    if not os.path.isdir(SHARED):
        problems.append(f"There was no {SHARED} when this page started, so nothing shared is counted. "
                        "Once there is, restart storage-limits")
    shared_files = ledger.totals()
    for user in attempt([], files.users):
        name = user["username"]
        # a login whose home is not a person's folder, such as the admin's, has no space of its own
        own = user.get("home_dir", "").rstrip("/") == f"{HOME}/{name}"
        if own or shared_files.get(name):
            people[name] = {"name": name, "files": {
                "used": user.get("used_quota_size", 0), "limit": user.get("quota_size") or None} if own else None}
    shared_photos = {}
    if "IMMICH_KEY_FILE" in ENV:
        users = attempt([], photos.users)
        shared_photos = attempt(None, photos.shared) if users else None
        if users and shared_photos is None and not any(problem.startswith(photos.name) for problem in problems):
            problems.append(f"Photos app: the key's account is not in a shared album named {ALBUM}, "
                            "so photos added there are not shown")
        for user in users:
            if user.get("deletedAt"):
                continue
            # Immich keeps the username as the storage label, which is what SFTPGo's accounts are named
            name = user.get("storageLabel") or user["email"]
            person = people.setdefault(name, {"name": name, "files": None})
            person["title"] = user.get("name")
            person["photos"] = {"id": user["id"], "used": user.get("quotaUsageInBytes") or 0,
                                "limit": user.get("quotaSizeInBytes")}
            person["shared_photos"] = (shared_photos or {}).get(user["id"], 0)
    else:
        problems.append("Photos app: no key yet, so photos are not shown")
    for name, person in people.items():
        person["shared_files"] = shared_files.pop(name, 0)
    return {"people": sorted(people.values(), key=lambda person: person["name"].lower()),
            "unknown": sum(shared_files.values()), "problems": problems, "at": time.time(),
            "photos_known": shared_photos is not None and "IMMICH_KEY_FILE" in ENV}


def state(fresh=False):
    with cache_lock:
        if fresh or time.time() - cache["at"] > CACHE_SECONDS:
            cache.update(state=gather(), at=time.time())
        return cache["state"]


# -- The page --

def size(count):
    for unit, scale in (("TB", TB), ("GB", 1024 ** 3), ("MB", 1024 ** 2)):
        if count >= scale:
            return f"{count / scale:.2f}".rstrip("0").rstrip(".") + f" {unit}"
    return "0" if not count else "under 1 MB"


def in_tb(count):
    return "" if count is None else f"{count / TB:.3f}".rstrip("0").rstrip(".")


def parse_limit(text, what):
    """Bytes for a number of TB, None for a blank one, meaning no limit"""
    text = text.strip()
    if not text:
        return None
    if not re.fullmatch(r"\d{1,3}(\.\d{1,3})?", text) or not float(text):
        raise Problem(f"The {what} limit has to be a number of TB such as 1.5, or blank for no limit")
    return round(float(text) * TB)


STYLE = """
:root { color-scheme: light dark; --bg: #f6f6f4; --card: #fff; --ink: #1d1d1b; --soft: #63635e; --line: #dcdcd6;
  --track: #e8e8e3; --over: #b3261e; }
@media (prefers-color-scheme: dark) { :root { --bg: #161615; --card: #20201e; --ink: #efefeb; --soft: #a5a59e;
  --line: #3a3a36; --track: #34342f; --over: #ff8a80; } }
* { box-sizing: border-box; }
body { margin: 0; background: var(--bg); color: var(--ink); font: 16px/1.45 system-ui, sans-serif; }
main { max-width: 60rem; margin: 0 auto; padding: 2rem 1rem 4rem; }
header { display: flex; flex-wrap: wrap; align-items: baseline; justify-content: space-between; gap: .25rem 1rem; }
h1 { font-size: 1.6rem; margin: 0; } h2 { font-size: 1.15rem; margin: 0; }
p { margin: .5rem 0; } .soft { color: var(--soft); font-size: .9rem; } a { color: inherit; }
.note { border-left: 4px solid var(--accent); background: var(--card); padding: .6rem .9rem; margin: 1rem 0; }
.card { background: var(--card); border: 1px solid var(--line); border-radius: 10px; padding: 1rem 1.1rem; margin: 1rem 0; }
.columns { display: grid; grid-template-columns: repeat(3, 1fr); gap: 1.5rem; margin-top: .8rem; }
.label { font-weight: 600; } .figure { font-variant-numeric: tabular-nums; margin: .15rem 0 .4rem; }
.over { color: var(--over); font-weight: 600; }
progress { display: block; width: 100%; height: 8px; border: 0; border-radius: 4px; overflow: hidden; background: var(--track);
  appearance: none; }
progress::-webkit-progress-bar { background: var(--track); } progress::-webkit-progress-value { background: var(--accent); }
progress::-moz-progress-bar { background: var(--accent); }
.limit { display: flex; align-items: center; gap: .4rem; margin-top: .7rem; font-size: .9rem; }
input { width: 5.5rem; font: inherit; padding: .35rem .5rem; border: 1px solid var(--soft); border-radius: 6px;
  background: var(--bg); color: inherit; }
button { font: inherit; font-weight: 600; padding: .4rem 1.1rem; border-radius: 6px; border: 1px solid var(--ink);
  background: var(--ink); color: var(--card); cursor: pointer; }
:focus-visible { outline: 3px solid var(--accent); outline-offset: 2px; }
.top { display: flex; align-items: center; justify-content: space-between; gap: 1rem; }
@media (max-width: 42rem) { .columns { grid-template-columns: 1fr; gap: 1.1rem; } }
"""


def space(kind, title, held, missing):
    if not held:
        return f'<div><div class="label">{title}</div><p class="soft">{missing}</p></div>'
    used, limit = held["used"], held["limit"]
    over = limit is not None and used > limit
    figure = f"{size(used)} of {size(limit)}" if limit else f"{size(used)}, no limit"
    bar = f'<progress max="{limit}" value="{min(used, limit)}" aria-label="{title} used"></progress>' if limit else ""
    return f"""<div><div class="label">{title}</div>
<div class="figure{' over' if over else ''}">{figure}{', over the limit' if over else ''}</div>{bar}
<label class="limit">Limit <input name="{kind}" value="{in_tb(limit)}" inputmode="decimal" autocomplete="off"> TB</label>
<input type="hidden" name="{kind}-was" value="{in_tb(limit)}"></div>"""


def card(person, photos_known):
    e = html.escape
    name = person["name"]
    shared_photos = size(person.get("shared_photos", 0)) if photos_known else "not known"
    editable = person["files"] or person.get("photos")
    title = person.get("title") or name
    login = "" if title.lower() == name.lower() else f' <span class="soft">{e(name)}</span>'
    return f"""<form class="card" method="post" action="/">
<input type="hidden" name="name" value="{e(name)}">
<div class="top"><h2>{e(title)}{login}</h2>{'<button>Save</button>' if editable else ''}</div>
<div class="columns">
{space("photos", "Own photos", person.get("photos"), "No photos account shown")}
{space("files", "Own files", person["files"], "No files space of their own")}
<div><div class="label">Added to Shared</div>
<div class="figure">Files: {size(person["shared_files"])}<br>Photos: {shared_photos}</div></div>
</div></form>"""


def page(message=None):
    now = state()
    e = html.escape
    people = now["people"]
    limits = [held["limit"] for person in people for held in (person["files"], person.get("photos")) if held]
    promised = size(sum(limit or 0 for limit in limits)) + (
        ", and some have no limit" if None in limits else "")
    shared = sum(person["shared_files"] for person in people) + now["unknown"]
    notes = "".join(f'<p class="note" role="status">{e(note)}</p>' for note in ([message] if message else []) + now["problems"])
    unknown = f", of which {size(now['unknown'])} was added before this page kept track" if now["unknown"] else ""
    return f"""<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Storage limits</title>
<meta name="viewport" content="width=device-width, initial-scale=1"><style>:root {{ --accent: {e(ENV.get('ACCENT', '#F55927'))}; }}
{STYLE}</style></head><body><main>
<header><h1>Storage limits</h1><span class="soft">Counted at {time.strftime('%H:%M', time.localtime(now['at']))}.
<a href="/?fresh">Count again</a></span></header>
<p>Everyone's limits add up to {promised}. The shared folder holds {size(shared)}{unknown}.</p>{notes}
{''.join(card(person, now['photos_known']) for person in people)}
<p class="soft">A blank limit means no limit. A limit below what someone already has deletes nothing; it stops them adding more.
Photos in the shared album also count towards the limit of whoever added them. Shared files do not.</p>
</main></body></html>"""


def save(form, who):
    person = next((person for person in state()["people"] if person["name"] == form.get("name")), None)
    if not person:
        raise Problem("There is no such person")
    changes = []
    for kind, app, key in (("photos", photos, lambda: person["photos"]["id"]), ("files", files, lambda: person["name"])):
        if kind in form and person.get(kind) and form[kind].strip() != form.get(f"{kind}-was"):
            changes.append((kind, app, key(), parse_limit(form[kind], kind)))
    if not changes:
        return "Nothing was changed"
    saved = []
    try:
        for kind, app, key, limit in changes:
            app.set_limit(key, limit)
            saved.append(f"{kind} limit is now {size(limit) if limit else 'off'}")
            print(f"{who} set the {kind} limit of {person['name']} to {limit}", flush=True)
    except Problem as problem:
        done = f" Before that, {person['name']}'s {saved[0]}." if saved else ""
        raise Problem(f"The {kind} limit was not saved. {problem}.{done}") from problem
    finally:
        cache["at"] = 0
    return f"Saved. {person['name']}'s {' and '.join(saved)}."


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def body(self, most):
        length = int(self.headers.get("Content-Length") or 0)
        if not 0 <= length <= most:
            raise ValueError("too long")
        return self.rfile.read(length)

    def reply(self, code, text="", **headers):
        data = text.encode()
        self.send_response(code)
        for name, value in {
            "Content-Type": "text/html; charset=utf-8", "Content-Length": str(len(data)), "Cache-Control": "no-store",
            "Content-Security-Policy": "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; "
                                       "frame-ancestors 'none'; base-uri 'none'",
            "X-Content-Type-Options": "nosniff", "Referrer-Policy": "same-origin", **headers}.items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(data)


class Page(Handler):
    def do_GET(self):
        path, _, query = self.path.partition("?")
        if path != "/":
            return self.reply(404, "Not found")
        if query == "fresh":
            state(fresh=True)
            return self.reply(303, Location="/")
        self.reply(200, page())

    def do_POST(self):
        # only from this page: another site's form would carry the sign-in along with it
        if self.headers.get("Origin") != ENV["PAGE_URL"] or self.path != "/":
            return self.reply(403, "Refused")
        try:
            form = dict(urllib.parse.parse_qsl(self.body(10_000).decode(), keep_blank_values=True))
        except ValueError:
            return self.reply(400, "Not understood")
        try:
            self.reply(200, page(save(form, self.headers.get("Remote-User", "someone"))))
        except Problem as problem:
            self.reply(200, page(str(problem)))


class Events(Handler):
    def do_POST(self):
        try:
            ledger.event(json.loads(self.body(1_000_000)))
        except (ValueError, KeyError, TypeError):
            return self.reply(400)
        self.reply(200)


if __name__ == "__main__":
    ledger = Ledger(os.path.join(ENV["STATE_DIRECTORY"], "shared.db"))
    events = ThreadingHTTPServer(("127.0.0.1", int(ENV["EVENTS_PORT"])), Events)
    threading.Thread(target=events.serve_forever, daemon=True).start()
    ThreadingHTTPServer(("127.0.0.1", int(ENV["PORT"])), Page).serve_forever()
