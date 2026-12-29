# Helpers for acting as the site's users, from the internet. Every test password is the same.
import base64
import email
import email.policy
import hashlib
import hmac

PASSWORD = "tests-only-tests-only-tests-only-tests"
_codes = {}  # each person's TOTP secret, and the last interval used


def _post(url, body, options=""):
    data = json.dumps(body).replace("'", "'\\''")
    return outside.succeed(f"curl -sSf -m 30 -H 'Content-Type: application/json' {options} --data-binary '{data}' '{url}'")


def post_as(name, url, body, method="POST"):
    return json.loads(_post(url, body, f"-X {method} -b /tmp/{name}.cookies -c /tmp/{name}.cookies"))


def lldap_token(name="admin"):
    """A login token for LLDAP. The admin's is valid until LLDAP restarts, which resets its password."""
    return json.loads(_post("https://users.example.org/auth/simple/login", {"username": name, "password": PASSWORD}))["token"]


def ask_lldap(token, query, **variables):
    answer = json.loads(_post("https://users.example.org/api/graphql", {"query": query, "variables": variables}, f"-H 'Authorization: Bearer {token}'"))
    assert not answer.get("errors"), answer
    return answer["data"]


def add_person(name, *groups, display_name=None):
    token = lldap_token()
    ask_lldap(token, "mutation ($user: CreateUserInput!) { createUser(user: $user) { id } }",
              user={"id": name, "email": f"{name}@example.net", "displayName": display_name or name})
    outside.succeed(f"lldap_set_password --base-url https://users.example.org --admin-username admin --admin-password {PASSWORD} --username {name} --password {PASSWORD}")
    join(name, *groups)


def join(name, *groups):
    """Adds someone to groups. A group only exists while an app in the site uses it."""
    token = lldap_token()
    ids = {group["displayName"]: group["id"] for group in ask_lldap(token, "{ groups { id displayName } }")["groups"]}
    for group in groups:
        ask_lldap(token, "mutation ($user: String!, $group: Int!) { addUserToGroup(userId: $user, groupId: $group) { ok } }", user=name, group=ids[group])


def sign_in(name, timeout=30):
    """Signs someone in with a new session."""
    outside.succeed(f"rm -f /tmp/{name}.cookies")
    outside.wait_until_succeeds(
        f"curl -sSf -m 10 -c /tmp/{name}.cookies -H 'Content-Type: application/json' "
        f"--data-binary '{json.dumps(dict(username=name, password=PASSWORD, keepMeLoggedIn=False))}' "
        "https://auth.example.org/api/firstfactor", timeout=timeout)


def _code(name):
    """Someone's next TOTP code. Each can be used once, and is accepted one interval early or late."""
    secret, last = _codes[name]
    interval = max(last + 1, int(time.time() // 30) - 1)
    time.sleep(max(0, (interval - 1) * 30 - time.time()))
    _codes[name] = secret, interval
    digest = hmac.new(base64.b32decode(secret), interval.to_bytes(8, "big"), hashlib.sha1).digest()
    at = digest[-1] & 15
    return f"{(int.from_bytes(digest[at:at + 4], 'big') & 0x7FFFFFFF) % 1000000:06}"


def sign_in_twice(name):
    """Signs someone in with a second factor, registering a device first if needed."""
    sign_in(name)
    ask = lambda path, body, method="POST": post_as(name, f"https://auth.example.org/api/{path}", body, method)
    if name not in _codes:
        # Authelia emails a code to confirm a new device
        had = len(messages())
        ask("user/session/elevation", {})
        deadline = time.time() + 30
        while len(messages()) == had:
            assert time.time() < deadline, f"{name} did not receive Authelia's code"
            time.sleep(0.5)
        text = email.message_from_string(messages()[-1]["message"], policy=email.policy.default).get_body(("plain",)).get_content()
        ask("user/session/elevation", {"otc": re.search(r"-{9,}\s+(\S+)\s+-{9,}", text)[1]}, "PUT")
        secret = ask("secondfactor/totp/register", {"algorithm": "SHA1", "length": 6, "period": 30}, "PUT")["data"]["base32_secret"]
        _codes[name] = secret + "=" * (-len(secret) % 8), 0
        ask("secondfactor/totp/register", {"token": _code(name)})
    ask("secondfactor/totp", {"token": _code(name)})


def visit(url, name=None, options=""):
    """Opens a page, following redirects, and returns the status, final address and content."""
    cookies = f"-c /tmp/{name}.cookies -b /tmp/{name}.cookies" if name else ""
    out = outside.succeed(f"curl -sSL -m 30 {cookies} {options} -A Mozilla/5.0 -w '\\n%{{http_code}} %{{url_effective}}' '{url}'")
    body, _, last = out.rpartition("\n")
    status, _, address = last.partition(" ")
    print(f"{name or 'a visitor'} opened {url}: {status} at {address.partition('?')[0]}")
    return int(status), address, body
