#!/usr/bin/env python3
"""List, show, and reply to Harksome helpdesk requests.

Uses a supplied database URL and the local `psql` client. SQL is sent on stdin
(`psql -f -`) so variables and reply text never enter process arguments. The
database URL is mapped to libpq environment variables, not argv. Does not send
email or any other outbound message. `list` omits message bodies; `show --id`
prints the full request text for the operator.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from urllib.parse import parse_qs, unquote, urlparse
from uuid import UUID, uuid4

MAX_REPLY_BYTES = 4000
ALLOWED_STATUS = frozenset({"open", "replied", "all"})
PG_ENV_KEYS = (
    "PGHOST",
    "PGPORT",
    "PGUSER",
    "PGPASSWORD",
    "PGDATABASE",
    "PGSSLMODE",
    "PGPASSFILE",
)


class QueueError(RuntimeError):
    """Operator CLI refusal or database failure."""


def database_url() -> str:
    for key in ("DATABASE_URL", "COMET_DATABASE_URL", "COMET_DB_URL"):
        value = os.environ.get(key, "").strip()
        if value:
            return value
    raise QueueError("Set DATABASE_URL to the helpdesk database")


def parse_uuid(value: str, label: str) -> str:
    try:
        parsed = UUID(value)
    except ValueError as exc:
        raise QueueError(f"Invalid {label}") from exc
    if parsed.int == 0:
        raise QueueError(f"Invalid {label}")
    return str(parsed)


def bounded_reply(value: str) -> str:
    if "\x00" in value:
        raise QueueError("Invalid reply")
    text = value.strip()
    encoded = text.encode("utf-8")
    if not text or len(encoded) > MAX_REPLY_BYTES or any(ord(ch) < 32 for ch in text):
        raise QueueError("Invalid reply (1–4000 bytes)")
    return text


def dollar_quote(value: str) -> str:
    tag = "hs" + uuid4().hex
    while f"${tag}$" in value:
        tag = "hs" + uuid4().hex
    return f"${tag}${value}${tag}$"


def connection_env(url: str) -> dict[str, str]:
    parsed = urlparse(url)
    if parsed.scheme not in {"postgres", "postgresql"}:
        raise QueueError("DATABASE_URL must be a postgres URL")
    env = os.environ.copy()
    for key in PG_ENV_KEYS:
        env.pop(key, None)
    query = parse_qs(parsed.query)
    host = query.get("host", [None])[0] or parsed.hostname
    if host:
        env["PGHOST"] = unquote(host)
    if parsed.port or query.get("port"):
        env["PGPORT"] = str(parsed.port or query["port"][0])
    if parsed.username:
        env["PGUSER"] = unquote(parsed.username)
    if parsed.password is not None:
        env["PGPASSWORD"] = unquote(parsed.password)
    database = unquote(parsed.path.lstrip("/"))
    if not database:
        raise QueueError("DATABASE_URL must include a database name")
    env["PGDATABASE"] = database
    if "sslmode" in query and query["sslmode"]:
        env["PGSSLMODE"] = query["sslmode"][0]
    return env


def run_psql(sql: str) -> str:
    command = [
        "psql",
        "-X",
        "-q",
        "-v",
        "ON_ERROR_STOP=1",
        "-A",
        "-t",
        "-F",
        "\t",
        "-f",
        "-",
    ]
    try:
        completed = subprocess.run(
            command,
            input=sql,
            check=False,
            capture_output=True,
            text=True,
            env=connection_env(database_url()),
        )
    except FileNotFoundError as exc:
        raise QueueError("psql is required") from exc
    if completed.returncode != 0:
        raise QueueError("Database operation failed")
    return completed.stdout


def list_requests(status: str) -> int:
    if status not in ALLOWED_STATUS:
        raise QueueError("Invalid status filter")
    if status == "all":
        sql = (
            "SELECT id, topic, status, created_at "
            "FROM helpdesk_requests "
            "ORDER BY created_at DESC, id DESC "
            "LIMIT 200;\n"
        )
    else:
        sql = (
            "SELECT id, topic, status, created_at "
            "FROM helpdesk_requests "
            f"WHERE status = {dollar_quote(status)} "
            "ORDER BY created_at DESC, id DESC "
            "LIMIT 200;\n"
        )
    output = run_psql(sql)
    rows = [line for line in output.splitlines() if line.strip()]
    if not rows:
        print("No helpdesk requests.")
        return 0
    print("id\ttopic\tstatus\tcreated_at")
    for row in rows:
        print(row)
    print(f"{len(rows)} request(s).")
    return 0


def show_request(request_id: str) -> int:
    request_id = parse_uuid(request_id, "request id")
    output = run_psql(
        "SELECT json_build_array(id, topic, status, created_at, message, coalesce(reply, '')) "
        "FROM helpdesk_requests "
        f"WHERE id = '{request_id}'::uuid;\n"
    ).rstrip("\n")
    if not output:
        raise QueueError("Request unavailable")
    parts = json.loads(output)
    if len(parts) != 6:
        raise QueueError("Request unavailable")
    req_id, topic, status, created_at, message, reply = parts
    print(f"id\t{req_id}")
    print(f"topic\t{topic}")
    print(f"status\t{status}")
    print(f"created_at\t{created_at}")
    print(f"message\t{message}")
    print(f"reply\t{reply}")
    return 0


def read_reply() -> str:
    if sys.stdin.isatty():
        raise QueueError("Pipe the reply text on stdin")
    return bounded_reply(sys.stdin.read())


def store_reply(request_id: str, confirm: str) -> int:
    request_id = parse_uuid(request_id, "request id")
    confirm = parse_uuid(confirm, "confirmation")
    if request_id != confirm:
        raise QueueError("Confirmation must match the request id")
    reply = read_reply()
    existing = run_psql(
        "SELECT status FROM helpdesk_requests "
        f"WHERE id = '{request_id}'::uuid;\n"
    ).strip()
    if not existing:
        raise QueueError("Request unavailable")
    quoted = dollar_quote(reply)
    if existing == "replied":
        current = run_psql(
            "SELECT reply FROM helpdesk_requests "
            f"WHERE id = '{request_id}'::uuid;\n"
        ).rstrip("\n")
        if current == reply:
            print(f"{request_id}\treplied")
            return 0
        raise QueueError("Request already has a reply")
    updated = run_psql(
        "UPDATE helpdesk_requests "
        f"SET reply = {quoted}, status = 'replied', replied_at = now() "
        f"WHERE id = '{request_id}'::uuid AND status = 'open' AND reply IS NULL "
        "RETURNING id, status;\n"
    ).strip()
    if not updated:
        raise QueueError("Request unavailable")
    print(updated)
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="List, show, or reply to Harksome helpdesk requests."
    )
    sub = parser.add_subparsers(dest="command", required=True)
    listed = sub.add_parser("list", help="List request ids without message bodies")
    listed.add_argument(
        "--status",
        default="open",
        choices=sorted(ALLOWED_STATUS),
        help="Filter by status (default: open)",
    )
    shown = sub.add_parser("show", help="Show one request with full message and reply")
    shown.add_argument("--id", required=True, help="Helpdesk request UUID")
    replied = sub.add_parser("reply", help="Store an in-app reply for one request")
    replied.add_argument("--id", required=True, help="Helpdesk request UUID")
    replied.add_argument(
        "--confirm",
        required=True,
        help="Repeat the request UUID to confirm the write",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "list":
            return list_requests(args.status)
        if args.command == "show":
            return show_request(args.id)
        if args.command == "reply":
            return store_reply(args.id, args.confirm)
        raise QueueError("Unsupported command")
    except QueueError as exc:
        print(str(exc), file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
