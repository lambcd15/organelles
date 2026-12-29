# Helpers for querying the `outside` machine
import json as _json


def _ask_outside(path):
    return _json.loads(outside.succeed(f"curl -sf http://localhost:8000/{path}"))


def outside_records(offered=False):
    """Records in the site's zone as (name, type, rdata) tuples. With offered, leaves out those marked offline."""
    return {(name, kind, rdata) for name, kind, _, rdata in _ask_outside("records/offered" if offered else "records")}


def provider_fails(mode):
    """Makes the DNS provider's API return errors ("error") or not respond ("timeout")."""
    outside.succeed(f"curl -sf -X POST http://localhost:8000/provider/{mode}")


def provider_recovers():
    outside.succeed("curl -sf -X POST http://localhost:8000/provider/well")


def alerts():
    """Alerts sent to ntfy.sh."""
    return _ask_outside("alerts")


def messages():
    """Mail sent to other domains, or through the relay at smtp.example.net."""
    return _ask_outside("messages")


def unexpected_hosts():
    """Hosts that received web requests but are not simulated."""
    return sorted({request["host"] for request in _ask_outside("unexpected")})
