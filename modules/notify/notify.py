"""Queue a message to the server's owner, and send what is queued.

notify.py SETTINGS queue [--urgent] [--html FILE] SUBJECT < message
notify.py SETTINGS send TOPIC_FILE [--from-file FILE] [--to-file FILE]
"""

import argparse
import email.message
import email.utils
import json
import os
import pathlib
import smtplib
import sys
import time
import urllib.request

KEEP_DAYS = 14


def queue(settings, args):
    message = {
        "at": time.time(), "subject": args.subject, "text": sys.stdin.read(),
        "html": args.html.read_text() if args.html else None,
        # each route is struck off as it succeeds, so a retry repeats neither
        "routes": (["mail"] if settings["mail"] else []) + (["phone"] if args.urgent or not settings["mail"] else []),
    }
    path = pathlib.Path(settings["spool"], f"{time.time_ns()}-{os.getpid()}.json")
    save(path, message)


def save(path, message):
    # the path unit looks only for *.json, so it never sees half a message
    partial = path.with_suffix(".partial")
    partial.write_text(json.dumps(message))
    partial.replace(path)


def mail(settings, message, _):
    out = email.message.EmailMessage()
    out["From"] = email.utils.formataddr((settings["host"], settings["email"]))
    out["To"] = settings["to"]
    out["Subject"] = " ".join(message["subject"].split())
    out["Date"] = email.utils.formatdate(message["at"])
    out["Message-ID"] = email.utils.make_msgid(domain=f"{settings['host']}.invalid")
    out.set_content(message["text"])
    if message["html"]:
        out.add_alternative(message["html"], subtype="html")
    with smtplib.SMTP("127.0.0.1", settings["smtp-port"], timeout=60) as server:
        server.send_message(out)


def phone(settings, message, topic):
    body = {
        "topic": topic, "title": message["subject"], "priority": 4, "tags": ["warning"],
        # ntfy turns anything over 4 KB into an attachment
        "message": message["text"][:1500],
    }
    request = urllib.request.Request(settings["ntfy"], json.dumps(body).encode(), {"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=30):
        pass


def send(settings, args):
    topic = args.topic_file.read_text().strip()
    if args.from_file:
        settings["email"] = args.from_file.read_text().strip()
    settings["to"] = args.to_file.read_text().strip() if args.to_file else settings["email"]
    failed = False
    for path in sorted(pathlib.Path(settings["spool"]).glob("*.json")):
        message = json.loads(path.read_text())
        for route in list(message["routes"]):
            try:
                {"mail": mail, "phone": phone}[route](settings, message, topic)
            except (OSError, smtplib.SMTPException) as error:
                print(f"{route}: {message['subject']!r} not sent: {error}", file=sys.stderr)
                continue
            message["routes"].remove(route)
            save(path, message)
            print(f"{route}: sent {message['subject']!r}")
        if not message["routes"]:
            path.unlink()
        elif time.time() - message["at"] > KEEP_DAYS * 86400:
            print(f"gave up on {message['subject']!r} after {KEEP_DAYS} days", file=sys.stderr)
            path.unlink()
        else:
            failed = True
    sys.exit(1 if failed else 0)


def main():
    parser = argparse.ArgumentParser(prog="notify")
    parser.add_argument("settings", type=lambda path: json.loads(pathlib.Path(path).read_text()))
    commands = parser.add_subparsers(required=True)
    queued = commands.add_parser("queue")
    queued.add_argument("--urgent", action="store_true", help="send to the phone as well as by mail")
    queued.add_argument("--html", type=pathlib.Path, help="the message as HTML too, for mail")
    queued.add_argument("subject")
    queued.set_defaults(run=queue)
    sending = commands.add_parser("send")
    sending.add_argument("topic_file", type=pathlib.Path)
    sending.add_argument("--from-file", type=pathlib.Path, help="the relay's account, if not in the settings")
    sending.add_argument("--to-file", type=pathlib.Path, help="who mail goes to, if not that account")
    sending.set_defaults(run=send)
    args = parser.parse_args()
    args.run(args.settings, args)


main()
