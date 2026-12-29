"""What each person stores in Immich and SFTPGo, and forms to change their limits.

People come from LLDAP: whoever may use an app is given an account there before they first sign in.
Nobody's account or files are ever deleted here, whoever leaves LLDAP.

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
ROSTER = ENV["ACCOUNTS_FILE"]
# By app, the LLDAP groups Authelia lets in
GROUPS = json.loads(ENV["APP_GROUPS"])
ADMIN_GROUP = ENV["ADMIN_GROUP"]
READ_ONLY = ["list", "download", "copy"]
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

    def change(self, username, alter):
        path = "/users/" + urllib.parse.quote(username, safe="")
        user = self.call("GET", path)
        alter(user)
        self.call("PUT", path, user)

    def set_limit(self, username, size):
        self.change(username, lambda user: user.update(quota_size=size or 0))

    def set_shared(self, username, may_add):
        self.change(username, lambda user: user["permissions"].update({"/Shared": ["*"] if may_add else READ_ONLY}))

    def folders(self):
        return {folder["name"]: folder for folder in self.call("GET", "/folders?limit=500")}

    def create(self, person):
        name = person["id"]
        there = self.folders()
        for folder, path in (("shared", SHARED), ("immich", ENV["PHOTOS_DIR"])):
            if folder not in there:
                self.call("POST", "/folders", {"name": folder, "mapped_path": path})
        self.call("POST", "/users", {
            "username": name, "email": person["email"], "status": 1, "home_dir": f"{HOME}/{name}",
            "quota_size": int(ENV["FILES_LIMIT"]),
            "permissions": {"/": ["*"], "/Photos": READ_ONLY, "/Shared": READ_ONLY},
            "virtual_folders": [
                {"name": "shared", "virtual_path": "/Shared", "quota_size": int(ENV["SHARED_LIMIT"])},
                {"name": "immich", "virtual_path": "/Photos", "subpath": name}]})

    def recount_shared(self, size):
        """SFTPGo counts only what passes through it, so files copied in on the disk need a scan"""
        if self.folders().get("shared", {}).get("used_quota_size", 0) != size:
            self.call("POST", "/quotas/folders/shared/scan")

    def resets_limits(self):
        """Whether a sign-in rule rewrites accounts each time, undoing what is set here"""
        actions = self.call("GET", "/eventactions?limit=500")
        return any(action["type"] == 13 and not action["options"].get("idp_config", {}).get("mode") for action in actions)


class Photos:
    name = "Photos app"

    def call(self, method, path, body=None):
        return request(self.name, method, ENV["IMMICH_URL"] + "/api" + path,
                       {"x-api-key": read_secret("IMMICH_KEY_FILE")}, body)

    def users(self):
        return self.call("GET", "/admin/users?withDeleted=true")

    def create(self, person):
        self.call("POST", "/admin/users", {
            "email": person["email"], "name": person["displayName"] or person["id"], "storageLabel": person["id"],
            "quotaSizeInBytes": int(ENV["PHOTOS_LIMIT"])})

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
        """Bytes in the shared folder by who added them, and those of nobody known by top-level folder"""
        with self.lock:
            owners = dict(self.db.execute("SELECT path, username FROM added"))
        sizes, unknown = {}, {}
        for file, size in walk(SHARED):
            if file in owners:
                sizes[owners[file]] = sizes.get(owners[file], 0) + size
            else:
                top, below, _ = file[len(SHARED) + 1:].partition("/")
                top = top if below else ""
                unknown[top] = unknown.get(top, 0) + size
        return sizes, unknown

    def claim(self, top, username):
        """Credit the files of nobody known in a top-level folder, or with no name those beside the folders"""
        with self.lock, self.db:
            owned = {path for path, in self.db.execute("SELECT path FROM added")}
            for file, _ in walk(os.path.join(SHARED, top)):
                if file not in owned and (top or os.path.dirname(file) == SHARED):
                    self.credit(file, username)


files, photos = Files(), Photos()
ledger = None


# -- Everyone, from LLDAP and both apps --

cache = {"at": 0, "state": None}
cache_lock = threading.Lock()
# What the last round of making accounts could not do
account_problems = []


def read_roster():
    """LLDAP's people by username, its own admin aside, or None when that is not known"""
    try:
        if time.time() - os.path.getmtime(ROSTER) > 900:
            return None
        with open(ROSTER, encoding="utf-8") as file:
            people = json.load(file)
    except (OSError, ValueError):
        return None
    people = {person["id"]: {**person, "groups": [group["displayName"] for group in person["groups"]]} for person in people}
    return {name: person for name, person in people.items() if "lldap_admin" not in person["groups"]} or None


def may_use(app, person):
    return bool(set(GROUPS[app]) & set(person["groups"]))


def label(user, roster):
    """Whose Immich account it is: it keeps the username as the storage label, and links sign-ins by email"""
    if user.get("storageLabel") in (roster or {}):
        return user["storageLabel"]
    by_email = {person["email"].lower(): name for name, person in (roster or {}).items()}
    return by_email.get(user["email"].lower()) or user.get("storageLabel") or user["email"]


def make_accounts(roster):
    """Give everyone in LLDAP the accounts they may use and lack, returning what went wrong"""
    problems = []
    apps = [(files, "files", lambda user: user["username"])]
    if "IMMICH_KEY_FILE" in ENV:
        apps.append((photos, "photos", lambda user: label(user, roster)))
    for app, kind, owner in apps:
        try:
            there = {owner(user) for user in app.users()}
            for name, person in roster.items():
                # an admin login may be meant to see everything, so is set up by hand
                if name in there or not may_use(kind, person) or ADMIN_GROUP in person["groups"]:
                    continue
                if not re.fullmatch(r"[a-z0-9][a-z0-9._-]*", name) or f"{HOME}/{name}" == SHARED:
                    problems.append(f"{app.name}: {name} cannot be used as a folder's name, so has no account")
                    continue
                app.create(person)
                print(f"Made {name} an account in the {app.name.lower()}", flush=True)
                cache["at"] = 0
        except Problem as problem:
            problems.append(f"Accounts could not all be made. {problem}")
    return problems


def follow_roster():
    done, at = None, 0
    while True:
        roster = read_roster()
        # what someone deletes in an app comes back within the hour, what fails is tried again sooner
        if roster and (roster != done or time.time() - at > (300 if account_problems else 3600)):
            account_problems[:] = make_accounts(roster)
            done, at = roster, time.time()
            cache["at"] = 0
        time.sleep(10)


def gather():
    problems, people = list(account_problems), {}

    def attempt(default, function):
        try:
            return function()
        except Problem as problem:
            if str(problem) not in problems:
                problems.append(str(problem))
            return default

    roster = read_roster()
    if roster is None:
        problems.append("The central account list cannot be read, so new people are not being added")
    for name, person in (roster or {}).items():
        people[name] = {"name": name, "title": person["displayName"], "listed": True, "admin": ADMIN_GROUP in person["groups"],
                        "may": {kind: may_use(kind, person) for kind in GROUPS}}
    if not os.path.isdir(SHARED):
        problems.append(f"There was no {SHARED} when this page started, so nothing shared is counted. "
                        "Once there is, restart storage-limits")
    shared_files, unknown = ledger.totals()
    accounts = attempt(None, files.users)
    for user in accounts or []:
        name = user["username"]
        # a login whose home is not a person's folder, such as the admin's, has no space of its own
        own = user.get("home_dir", "").rstrip("/") == f"{HOME}/{name}"
        if not own and name not in people and not shared_files.get(name):
            continue
        person = people.setdefault(name, {"name": name})
        shared = user["permissions"].get("/Shared")
        person["files"] = {"used": user.get("used_quota_size", 0), "limit": user.get("quota_size") or None,
                           "new": not user.get("last_login")} if own else None
        if own and shared:
            person["may_add"] = bool({"*", "upload"} & set(shared))
    if accounts:
        attempt(None, lambda: files.recount_shared(sum(shared_files.values()) + sum(unknown.values())))
        if attempt(False, files.resets_limits):
            problems.append("Storage app: a sign-in rule there resets everyone's files limit at each sign-in. "
                            "Set its action to only create accounts, or delete the rule: this page makes them now")
    shared_photos = None
    if "IMMICH_KEY_FILE" in ENV:
        users = attempt([], photos.users)
        shared_photos = attempt(None, photos.shared) if users else None
        if users and shared_photos is None and not any(problem.startswith(photos.name) for problem in problems):
            problems.append(f"Photos app: the key's account is not in a shared album named {ALBUM}, "
                            "so photos added there are not shown")
        for user in users:
            if user.get("deletedAt"):
                continue
            name = label(user, roster)
            person = people.setdefault(name, {"name": name})
            person.setdefault("title", user.get("name"))
            person["photos"] = {"id": user["id"], "used": user.get("quotaUsageInBytes") or 0,
                                "limit": user.get("quotaSizeInBytes"), "new": not user.get("oauthId")}
            person["shared_photos"] = (shared_photos or {}).get(user["id"], 0)
    else:
        problems.append("Photos app: no key yet, so photos are not shown")
    for name, person in people.items():
        person["shared_files"] = shared_files.pop(name, 0)
        person["gone"] = roster is not None and not person.get("listed")
    # whoever has gone from both apps and LLDAP, yet added files
    for name, count in shared_files.items():
        people[name] = {"name": name, "shared_files": count, "gone": roster is not None}
    return {"people": sorted(people.values(), key=lambda person: (person["gone"], person["name"].lower())),
            "unknown": unknown, "problems": problems, "at": time.time(), "photos_known": shared_photos is not None}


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
input:not([type]), select { font: inherit; padding: .35rem .5rem; border: 1px solid var(--soft); border-radius: 6px;
  background: var(--bg); color: inherit; }
input:not([type]) { width: 5.5rem; } input[type=checkbox] { width: 1.1rem; height: 1.1rem; accent-color: var(--ink); }
.row { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: .5rem 1rem;
  border-top: 1px solid var(--line); padding: .7rem 0; overflow-wrap: anywhere; }
button { font: inherit; font-weight: 600; padding: .4rem 1.1rem; border-radius: 6px; border: 1px solid var(--ink);
  background: var(--ink); color: var(--card); cursor: pointer; }
:focus-visible { outline: 3px solid var(--accent); outline-offset: 2px; }
.top { display: flex; align-items: center; justify-content: space-between; gap: 1rem; }
@media (max-width: 42rem) { .columns { grid-template-columns: 1fr; gap: 1.1rem; } }
"""


def space(kind, title, person):
    held = person.get(kind)
    may = person.get("may", {}).get(kind)
    group = html.escape(GROUPS[kind][0])
    if not held:
        why = ("Set up by hand, being an admin login" if may and person["admin"] else "Account being made" if may
               else f"Not in the {group} group" if may is False else "None")
        return f'<div><div class="label">{title}</div><p class="soft">{why}</p></div>'
    note = (f"Not in the {group} group, so cannot sign in" if may is False
            else "Has not signed in yet" if held["new"] and not person["gone"] else "")
    used, limit = held["used"], held["limit"]
    over = limit is not None and used > limit
    figure = f"{size(used)} of {size(limit)}" if limit else f"{size(used)}, no limit"
    bar = f'<progress max="{limit}" value="{min(used, limit)}" aria-label="{title} used"></progress>' if limit else ""
    return f"""<div><div class="label">{title}</div>
<div class="figure{' over' if over else ''}">{figure}{', over the limit' if over else ''}</div>{bar}
<label class="limit">Limit <input name="{kind}" value="{in_tb(limit)}" inputmode="decimal" autocomplete="off"> TB</label>
<input type="hidden" name="{kind}-was" value="{in_tb(limit)}">{f'<p class="soft">{note}</p>' if note else ''}</div>"""


def card(person, photos_known):
    e = html.escape
    name = person["name"]
    shared_photos = size(person.get("shared_photos", 0)) if photos_known else "not known"
    editable = person.get("files") or person.get("photos")
    adds = "" if "may_add" not in person else f"""<label class="limit"><input type="checkbox" name="add" value="yes"\
{' checked' if person['may_add'] else ''}> Can add and change files there</label>
<input type="hidden" name="add-was" value="{'yes' if person['may_add'] else ''}">"""
    gone = ('<p class="soft">Not in the central account list, so cannot sign in afresh. Nothing of theirs has been deleted.</p>'
            if person["gone"] else "")
    title = person.get("title") or name
    login = "" if title.lower() == name.lower() else f' <span class="soft">{e(name)}</span>'
    return f"""<form class="card" method="post" action="/">
<input type="hidden" name="name" value="{e(name)}">
<div class="top"><h2>{e(title)}{login}</h2>{'<button>Save</button>' if editable else ''}</div>{gone}
<div class="columns">
{space("photos", "Own photos", person)}
{space("files", "Own files", person)}
<div><div class="label">Added to Shared</div>
<div class="figure">Files: {size(person["shared_files"])}<br>Photos: {shared_photos}</div>{adds}</div>
</div></form>"""


def unclaimed(now):
    """Files copied in on the disk, or before this page kept track, to say whose they are"""
    if not now["unknown"]:
        return ""
    e = html.escape
    choices = "".join(f'<option value="{e(person["name"])}">{e(person.get("title") or person["name"])}</option>'
                      for person in now["people"])
    rows = "".join(f"""<form class="row" method="post" action="/"><input type="hidden" name="claim" value="{e(top)}">
<span><b>{e(top) if top else 'Files not in a folder'}</b> {size(count)}</span>
<span><label>Count as <select name="name">{choices}</select></label> <button>Save</button></span></form>"""
                   for top, count in sorted(now["unknown"].items(), key=lambda item: -item[1])[:100])
    return f"""<section class="card"><h2>Shared files nobody is down for</h2>
<p class="soft">These were copied straight onto the disk, or were there before this page kept track.</p>{rows}</section>"""


def page(message=None):
    now = state()
    e = html.escape
    people = now["people"]
    limits = [held["limit"] for person in people for held in (person.get("files"), person.get("photos")) if held]
    promised = size(sum(limit or 0 for limit in limits)) + (
        ", and some have no limit" if None in limits else "")
    shared = sum(person["shared_files"] for person in people) + sum(now["unknown"].values())
    notes = "".join(f'<p class="note" role="status">{e(note)}</p>' for note in ([message] if message else []) + now["problems"])
    return f"""<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Storage limits</title>
<meta name="viewport" content="width=device-width, initial-scale=1"><style>:root {{ --accent: {e(ENV.get('ACCENT', '#F55927'))}; }}
{STYLE}</style></head><body><main>
<header><h1>Storage limits</h1><span class="soft">Counted at {time.strftime('%H:%M', time.localtime(now['at']))}.
<a href="/?fresh">Count again</a></span></header>
<p>Everyone's limits add up to {promised}. The shared folder holds {size(shared)}.</p>{notes}
{''.join(card(person, now['photos_known']) for person in people)}
{unclaimed(now)}
<p class="soft">People are added and removed in the <a href="{e(ENV['USERS_URL'])}">central account list</a>. A blank limit means no limit. A limit below what someone already has deletes nothing; it stops them adding more.
Photos in the shared album also count towards the limit of whoever added them. Shared files do not.</p>
</main></body></html>"""


def save(form, who):
    person = next((person for person in state()["people"] if person["name"] == form.get("name")), None)
    if not person:
        raise Problem("There is no such person")
    if "claim" in form:
        if form["claim"] not in state()["unknown"]:
            raise Problem("There is no such folder any more")
        ledger.claim(form["claim"], person["name"])
        cache["at"] = 0
        return f"Saved. Those files now count as added by {person['name']}."
    changes = []
    for kind, app, key in (("photos", photos, lambda: person["photos"]["id"]), ("files", files, lambda: person["name"])):
        if kind in form and person.get(kind) and form[kind].strip() != form.get(f"{kind}-was"):
            changes.append((kind, app, key(), parse_limit(form[kind], kind)))
    may_add = form.get("add", "")
    regrant = "may_add" in person and may_add != form.get("add-was", may_add)
    if not changes and not regrant:
        return "Nothing was changed"
    saved, kind = [], ""
    try:
        for kind, app, key, limit in changes:
            app.set_limit(key, limit)
            saved.append(f"{kind} limit is now {size(limit) if limit else 'off'}")
            print(f"{who} set the {kind} limit of {person['name']} to {limit}", flush=True)
        if regrant:
            kind = "shared"
            files.set_shared(person["name"], may_add == "yes")
            saved.append("access to Shared is now " + ("to add and change files" if may_add else "read only"))
            print(f"{who} let {person['name']} {'change' if may_add else 'only read'} shared files", flush=True)
    except Problem as problem:
        done = f" Before that, {person['name']}'s {' and '.join(saved)}." if saved else ""
        what = "Access to Shared" if kind == "shared" else f"The {kind} limit"
        raise Problem(f"{what} was not saved. {problem}.{done}") from problem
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
    threading.Thread(target=follow_roster, daemon=True).start()
    ThreadingHTTPServer(("127.0.0.1", int(ENV["PORT"])), Page).serve_forever()
