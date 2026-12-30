#!/usr/bin/env python3
"""Repeatable black-box E2E harness for Comet against a disposable PostgreSQL database.

Exercises the compiled Rust `comet` binary, MCP Streamable HTTP endpoint (`/mcp`),
owner API (`/api/overview`, `/api/command`), bundled console assets, and real server
restarts using exclusively fictional `@example.invalid` data with real outreach OFF.

Scenarios that require unmerged downstream branches (delivery worker delivery worker,
integration outreach console, integration Unipile adapter, integration reply ingestion) or
external Railway/Codex operations are strictly reported as `PENDING` rather than
`PASS`. Pass `--expect-worker`, `--expect-replies`, `--expect-provider`,
`--expect-console`, or `--expect-all-local` to require those gates once branches
converge.

No third-party Python dependencies (Python 3.10+ standard library only).
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
import hashlib
import hmac
from http.client import HTTPConnection
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
from threading import Barrier
import time
import traceback
from typing import Any, Callable
from urllib.parse import parse_qs, urlsplit
from uuid import uuid4

PROTOCOL = "2025-11-25"
REPO_ROOT = Path(__file__).resolve().parents[1]
BASELINE_TOOLS = {
    "identity",
    "contact_search",
    "contact_context",
    "contact_create",
    "contact_update",
    "memory_add",
    "message_send",
    "message_status",
    "goal_save",
    "goal_list",
    "newsletter_audience",
    "newsletter_publish",
    "newsletter_status",
    "subscription_set",
    "subscription_list",
    "events_since",
    "wake_schedule",
    "wake_list",
    "wake_claim",
    "wake_complete",
    "record_save",
    "record_get",
    "record_search",
    "sender_list",
    "contact_reachability",
    "audience_list",
    "audience_get",
    "audience_save",
    "campaign_list",
    "campaign_get",
    "campaign_save",
    "plan_list",
    "plan_get",
    "plan_preview",
    "plan_save",
    "outreach_history",
    "delivery_history",
    "reply_list",
    "agent_list",
    "agent_admin_set",
}
OWNER_ONLY_COMMANDS = {
    "agent_set",
    "approval_decide",
    "plan_decide",
    "sender_save",
    "contact_address_set",
    "delegation_set",
    "inbound_record",
}
STALE_ERROR = "Record unavailable or version changed. Refresh and retry."


def uid() -> str:
    return str(uuid4())


def fictional_email(prefix: str = "contact", tag: str = "") -> str:
    suffix = f"+{tag}" if tag else ""
    email = f"{prefix}-{uid()[:8]}{suffix}@example.invalid"
    assert email.endswith(".invalid"), "Refusing non-fictional email domain"
    return email


def assert_local_database_url(database_url: str) -> None:
    """Refuse remote or production PostgreSQL targets."""
    parsed = urlsplit(database_url)
    if parsed.scheme not in {"postgres", "postgresql"}:
        raise ValueError(f"Unsupported DATABASE_URL scheme: {parsed.scheme!r}")
    host = parsed.hostname
    qs_hosts = parse_qs(parsed.query).get("host", [])
    allowed_hosts = {None, "", "127.0.0.1", "localhost", "::1"}
    if host not in allowed_hosts:
        raise ValueError(
            f"Refusing non-local DATABASE_URL host {host!r}; use a disposable local database."
        )
    for qh in qs_hosts:
        if qh not in {"127.0.0.1", "localhost", "::1"} and not qh.startswith("/"):
            raise ValueError(
                f"Refusing non-local DATABASE_URL query host {qh!r}; use a disposable local database."
            )


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def sign_unipile_webhook(secret: str, raw_body: bytes, ts: int | None = None) -> str:
    stamp = str(int(time.time()) if ts is None else int(ts))
    mac = hmac.new(secret.encode(), stamp.encode() + b"." + raw_body, hashlib.sha256).hexdigest()
    return f"t={stamp},v0={mac}"


def find_chrome_binary() -> str | None:
    override = os.environ.get("COMET_CHROME_BIN")
    if override and os.path.isfile(override) and os.access(override, os.X_OK):
        return override
    for candidate in ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser"):
        found = shutil.which(candidate)
        if found:
            return found
    for mac_path in (
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ):
        if os.path.isfile(mac_path) and os.access(mac_path, os.X_OK):
            return mac_path
    return None


def check_node_major(min_major: int = 22) -> tuple[bool, str]:
    node = shutil.which("node")
    if not node:
        return False, "node not found in PATH"
    proc = subprocess.run([node, "--version"], capture_output=True, text=True, timeout=10, check=False)
    if proc.returncode != 0:
        return False, f"node --version failed (exit {proc.returncode})"
    ver = proc.stdout.strip()
    match = re.match(r"^v?(\d+)", ver)
    if not match:
        return False, f"unparseable node version {ver!r}"
    major = int(match.group(1))
    return major >= min_major, ver


def validate_worker_health_payload(body: bytes) -> tuple[bool, str]:
    """Validate `/health` response for explicit `worker_healthy: true`.

    Returns `(False, reason)` ONLY when `/health` returns an empty DB-only body
    (pending telemetry). Any JSON payload missing `worker_healthy` or reporting
    anything other than boolean `True` raises AssertionError immediately.
    """
    if not body.strip():
        return (
            False,
            "/health returned HTTP 200 with empty body (missing required JSON worker_healthy=true field).",
        )
    try:
        parsed = json.loads(body)
    except json.JSONDecodeError as exc:
        raise AssertionError(f"/health returned non-JSON body: {exc}") from exc
    if not isinstance(parsed, dict):
        raise AssertionError(f"/health JSON must be an object, got {type(parsed).__name__}")
    if "worker_healthy" not in parsed:
        raise AssertionError(f"/health JSON missing required field 'worker_healthy': {parsed}")
    if parsed["worker_healthy"] is not True:
        raise AssertionError(
            f"/health field 'worker_healthy' must be boolean true, got {parsed['worker_healthy']!r}"
        )
    if "database_ready" in parsed and parsed["database_ready"] is not True:
        raise AssertionError(f"/health database_ready is not true: {parsed}")
    if "external_delivery" in parsed and parsed["external_delivery"] is not False:
        raise AssertionError(f"/health external_delivery must remain false: {parsed}")
    worker_obj = parsed.get("worker")
    if isinstance(worker_obj, dict):
        if worker_obj.get("running") is not True:
            raise AssertionError(f"/health worker.running is not true: {parsed}")
    return True, f"/health reported worker_healthy=true: {parsed}"


def validate_console_browser_output(returncode: int, stdout: str, stderr: str) -> None:
    """Require exit 0 AND the explicit stdout success marker from tests/console_e2e.mjs."""
    combined = stdout + "\n" + stderr
    if returncode != 0:
        raise AssertionError(
            f"tests/console_e2e.mjs exited with code {returncode}:\n{combined[-2500:]}"
        )
    if "ALL E2E CHECKS PASSED" not in stdout:
        raise AssertionError(
            "tests/console_e2e.mjs exited 0 without required stdout success marker "
            f"'ALL E2E CHECKS PASSED' (exit 0 alone is insufficient):\n{combined[-1500:]}"
        )


def load_watch_module(repo_root: Path) -> Any:
    watch_path = repo_root / "scripts" / "watch.py"
    scripts_dir = str(watch_path.parent)
    if scripts_dir not in sys.path:
        sys.path.insert(0, scripts_dir)
    spec = importlib.util.spec_from_file_location("comet_e2e_watch", watch_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Unable to load {watch_path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def build_unipile_account_bind_cmd(
    psql_bin: str,
    database_url: str,
    workspace_id: str,
    sender_id: str,
    provider_account_id: str,
) -> tuple[list[str], str]:
    """Build a psql command + stdin SQL that safely expands :'var' variables (never -c)."""
    cmd = [
        psql_bin,
        database_url,
        "-X",
        "-v",
        "ON_ERROR_STOP=1",
        "-v",
        f"ws_id={workspace_id}",
        "-v",
        f"sender_id={sender_id}",
        "-v",
        f"acct_id={provider_account_id}",
    ]
    sql = (
        "INSERT INTO unipile_accounts(workspace_id, sender_id, provider_account_id) "
        "VALUES (:'ws_id'::uuid, :'sender_id'::uuid, :'acct_id');\n"
    )
    return cmd, sql


def build_unipile_email_webhook_payload(
    provider_account_id: str,
    sender_address: str,
    from_email: str,
    subject: str,
    body_plain: str,
    *,
    prefix: str = "reply",
) -> dict[str, Any]:
    """Build a Unipile email.new payload with positive inbound direction proof (role=inbox + to_attendees)."""
    token = uid()
    return {
        "id": f"evt_{prefix}_{token}",
        "account_id": provider_account_id,
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": f"mail_{prefix}_{token}",
            "thread_id": f"thr_{prefix}_{token}",
            "from_attendee": {"identifier": from_email},
            "to_attendees": [{"identifier": sender_address}],
            "role": "inbox",
            "subject": subject,
            "body_plain": body_plain,
            "date": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
        },
    }


def child_env(database_url: str, port: int, extra: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ)
    # Never allow Railway, remote public binding, or live provider flags during local E2E verification.
    env.pop("RAILWAY_PUBLIC_DOMAIN", None)
    env.pop("COMET_HOST", None)
    env.pop("PORT", None)
    for key in tuple(env):
        if key.startswith(("COMET_RESEND_", "RESEND_", "COMET_NEWSLETTER_")):
            del env[key]
    env.pop("COMET_PROSPECT_OUTREACH", None)
    env.pop("COMET_AUTONOMOUS_OUTREACH", None)
    env.pop("COMET_UNIPILE_LIVE_DELIVERY", None)
    env.pop("COMET_UNIPILE_WORKSPACE_ALLOWLIST", None)
    env.pop("COMET_UNIPILE_WEBHOOK_ENABLED", None)
    env.pop("COMET_UNIPILE_WEBHOOK_SECRET", None)
    env.pop("COMET_UNIPILE_WEBHOOK_AUTH", None)
    env["DATABASE_URL"] = database_url
    env["COMET_PORT"] = str(port)
    env["COMET_SEED"] = "0"
    if extra:
        env.update(extra)
    return env


class CometServer:
    """Manages the real `comet` binary lifecycle for black-box start/stop/restart tests."""

    def __init__(self, binary: Path, database_url: str, port: int) -> None:
        self.binary = binary
        self.database_url = database_url
        self.port = port
        self.proc: subprocess.Popen[bytes] | None = None
        self.pid_history: list[int] = []
        self._log_file = tempfile.NamedTemporaryFile(prefix="comet-e2e-", suffix=".log", delete=False)
        self.log_path = Path(self._log_file.name)
        self._log_file.close()

    def run_cli(self, args: list[str], extra_env: dict[str, str] | None = None) -> dict[str, Any]:
        env = child_env(self.database_url, self.port, extra_env)
        proc = subprocess.run(
            [str(self.binary), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"`comet {' '.join(args)}` failed (exit {proc.returncode}): {proc.stderr.strip()}"
            )
        return json.loads(proc.stdout)

    def start(self) -> int:
        if self.proc is not None and self.proc.poll() is None:
            raise RuntimeError("Server is already running")
        env = child_env(self.database_url, self.port)
        log_handle = self.log_path.open("ab")
        try:
            self.proc = subprocess.Popen(
                [str(self.binary), "serve"],
                env=env,
                stdout=log_handle,
                stderr=subprocess.STDOUT,
            )
        finally:
            log_handle.close()
        self.pid_history.append(self.proc.pid)
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(
                    f"comet serve exited prematurely (code {self.proc.returncode}):\n{self.read_log()}"
                )
            try:
                conn = HTTPConnection("127.0.0.1", self.port, timeout=2)
                try:
                    conn.request("GET", "/health")
                    resp = conn.getresponse()
                    resp.read()
                    if resp.status == 200:
                        return self.proc.pid
                finally:
                    conn.close()
            except OSError:
                pass
            time.sleep(0.1)
        raise TimeoutError(f"comet serve did not become healthy on 127.0.0.1:{self.port}:\n{self.read_log()}")

    def stop(self, sig: int = signal.SIGINT) -> int:
        if self.proc is None:
            return 0
        if self.proc.poll() is None:
            self.proc.send_signal(sig)
            try:
                code = self.proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
                raise TimeoutError(f"comet serve did not shut down cleanly on signal {sig}")
        else:
            code = self.proc.returncode
        self.proc = None
        # Confirm loopback socket is actually closed after shutdown.
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
                if sock.connect_ex(("127.0.0.1", self.port)) != 0:
                    return code
            time.sleep(0.05)
        raise RuntimeError(f"Port 127.0.0.1:{self.port} still accepted connections after stop")

    def restart(self, pause_seconds: float = 0.0, sig: int = signal.SIGINT) -> tuple[int, int]:
        old_pid = self.proc.pid if self.proc is not None else -1
        code = self.stop(sig)
        if code != 0:
            raise AssertionError(f"Expected graceful signal {sig} shutdown exit code 0, got {code}")
        if pause_seconds > 0:
            time.sleep(pause_seconds)
        new_pid = self.start()
        if new_pid == old_pid:
            raise AssertionError("Expected a fresh process PID after restart")
        return old_pid, new_pid

    def read_log(self) -> str:
        try:
            return self.log_path.read_text(errors="replace")[-4000:]
        except OSError:
            return ""

    def cleanup(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            try:
                self.proc.send_signal(signal.SIGTERM)
                self.proc.wait(timeout=5)
            except Exception:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self.proc = None
        try:
            self.log_path.unlink(missing_ok=True)
        except OSError:
            pass


class CometClient:
    """Black-box HTTP client for Comet's MCP and owner APIs."""

    def __init__(self, host: str, port: int) -> None:
        if host not in {"127.0.0.1", "::1", "localhost"}:
            raise ValueError(f"Refusing non-loopback host {host!r}")
        self.host = host
        self.port = port

    def raw_http(
        self,
        method: str,
        path: str,
        *,
        token: str | None = None,
        payload: Any = None,
        key: str | None = None,
    ) -> tuple[int, dict[str, str], bytes]:
        headers = {"Accept": "application/json, text/event-stream"}
        if token is not None:
            headers["Authorization"] = f"Bearer {token}"
        if key is not None:
            headers["Idempotency-Key"] = key
        if path == "/mcp":
            headers["MCP-Protocol-Version"] = PROTOCOL
        body = None
        if payload is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(payload).encode()
        conn = HTTPConnection(self.host, self.port, timeout=20)
        try:
            conn.request(method, path, body, headers)
            resp = conn.getresponse()
            raw = resp.read()
            resp_headers = {k.lower(): v for k, v in resp.getheaders()}
            return resp.status, resp_headers, raw
        finally:
            conn.close()

    def http_json(
        self,
        path: str,
        token: str | None,
        payload: Any = None,
        *,
        key: str | None = None,
        expected_status: int = 200,
    ) -> Any:
        method = "GET" if payload is None else "POST"
        status, headers, raw = self.raw_http(method, path, token=token, payload=payload, key=key)
        if status != expected_status:
            snippet = raw.decode(errors="replace")[:300]
            raise AssertionError(
                f"{method} {path} returned HTTP {status}, expected {expected_status}: {snippet}"
            )
        if expected_status != 200:
            try:
                return json.loads(raw) if raw else None
            except json.JSONDecodeError:
                return raw.decode(errors="replace")
        if headers.get("content-type", "").startswith("text/event-stream"):
            for line in raw.splitlines():
                if line.startswith(b"data:") and line[5:].strip():
                    msg = json.loads(line[5:])
                    if payload is None or msg.get("id") == payload.get("id"):
                        return msg
            raise AssertionError("SSE stream ended without a matching JSON-RPC response")
        return json.loads(raw)

    def rpc(
        self,
        method: str,
        params: dict[str, Any],
        *,
        token: str | None,
        expected_status: int = 200,
    ) -> Any:
        req = {"jsonrpc": "2.0", "id": uid(), "method": method, "params": params}
        msg = self.http_json("/mcp", token, req, expected_status=expected_status)
        if expected_status != 200:
            return msg
        assert msg["id"] == req["id"], f"Mismatched JSON-RPC id: {msg}"
        assert "error" not in msg, f"Unexpected JSON-RPC error: {msg}"
        return msg["result"]

    def call(
        self,
        name: str,
        args: dict[str, Any] | None = None,
        *,
        token: str,
        expect_error: bool = False,
        error_exact: str | None = None,
        error_contains: str | None = None,
    ) -> Any:
        want_error = expect_error or error_exact is not None or error_contains is not None
        res = self.rpc("tools/call", {"name": name, "arguments": args or {}}, token=token)
        is_err = bool(res.get("isError"))
        if is_err != want_error:
            raise AssertionError(f"MCP tool {name} isError={is_err} (expected {want_error}): {res}")
        if want_error:
            text = res["content"][0]["text"]
            parsed = json.loads(text)
            err_msg = parsed.get("error", "")
            if error_exact is not None and err_msg != error_exact:
                raise AssertionError(f"{name} error {err_msg!r} != expected {error_exact!r}")
            if error_contains is not None and error_contains not in err_msg:
                raise AssertionError(f"{name} error {err_msg!r} does not contain {error_contains!r}")
            return err_msg
        return res["structuredContent"]

    def mutate(
        self,
        name: str,
        args: dict[str, Any],
        *,
        token: str,
        key: str | None = None,
        expect_error: bool = False,
        error_exact: str | None = None,
        error_contains: str | None = None,
    ) -> Any:
        return self.call(
            name,
            {**args, "request_id": key or uid()},
            token=token,
            expect_error=expect_error,
            error_exact=error_exact,
            error_contains=error_contains,
        )

    def command(
        self,
        name: str,
        args: dict[str, Any],
        *,
        token: str,
        key: str | None = None,
        expected_status: int = 200,
    ) -> Any:
        return self.http_json(
            "/api/command",
            token,
            {"name": name, "arguments": args},
            key=key or uid(),
            expected_status=expected_status,
        )

    def overview(self, token: str | None, *, expected_status: int = 200) -> Any:
        return self.http_json("/api/overview", token, expected_status=expected_status)


@dataclass
class ScenarioResult:
    id: str
    title: str
    status: str  # PASS | PENDING | FAIL
    gate: str  # core | worker | replies | provider | console | production
    duration_ms: int
    evidence: str
    prerequisite: str | None = None
    error: str | None = None


@dataclass
class E2EContext:
    repo_root: Path
    server: CometServer
    client: CometClient
    ws_a: dict[str, str]
    ws_b: dict[str, str]
    agent_a2: dict[str, str]
    dispatch_agent: dict[str, str]
    skip_slow_delivery: bool = False
    tools: dict[str, dict[str, Any]] = field(default_factory=dict)
    capabilities: dict[str, Any] = field(default_factory=dict)
    state: dict[str, Any] = field(default_factory=dict)

    @property
    def owner_a(self) -> str:
        return self.ws_a["human_token"]

    @property
    def agent_a1(self) -> str:
        return self.ws_a["agent_token"]

    @property
    def agent_a1_id(self) -> str:
        return self.ws_a["agent_id"]

    @property
    def agent_a2_token(self) -> str:
        return self.agent_a2["agent_token"]

    @property
    def agent_a2_id(self) -> str:
        return self.agent_a2["agent_id"]

    @property
    def dispatch_agent_token(self) -> str:
        return self.dispatch_agent["agent_token"]

    @property
    def dispatch_agent_id(self) -> str:
        return self.dispatch_agent["agent_id"]

    @property
    def owner_b(self) -> str:
        return self.ws_b["human_token"]

    @property
    def agent_b1(self) -> str:
        return self.ws_b["agent_token"]

    @property
    def agent_b1_id(self) -> str:
        return self.ws_b["agent_id"]

    def create_contact(self, name: str, *, token: str | None = None, tag: str = "", company: str = "Fictional Labs") -> dict[str, Any]:
        return self.client.mutate(
            "contact_create",
            {
                "name": name,
                "email": fictional_email(name.lower().replace(" ", "-"), tag=tag),
                "company": company,
                "notes": "Fictional E2E fixture",
            },
            token=token or self.agent_a1,
        )

    def create_sender(
        self,
        name: str,
        channel: str = "email",
        address: str | None = None,
        *,
        owner_token: str | None = None,
        extra: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        addr = address or (fictional_email("sender") if channel == "email" else f"fictional-{channel}-{uid()[:8]}")
        args: dict[str, Any] = {"name": name, "channel": channel, "address": addr}
        if extra:
            args.update(extra)
        return self.client.command("sender_save", args, token=owner_token or self.owner_a)

    def poll_until(self, predicate: Callable[[], Any], *, timeout: float = 25.0, interval: float = 0.5) -> Any:
        deadline = time.monotonic() + timeout
        last = None
        while time.monotonic() < deadline:
            last = predicate()
            if last:
                return last
            time.sleep(interval)
        return last


def scenario_health_console_and_auth(ctx: E2EContext) -> str:
    c = ctx.client
    # 1. Public health + security headers
    status, headers, _ = c.raw_http("GET", "/health")
    assert status == 200, f"/health returned {status}"
    assert headers.get("x-robots-tag") == "noindex, nofollow"
    assert headers.get("cache-control") == "no-store"
    assert headers.get("x-content-type-options") == "nosniff"
    assert headers.get("referrer-policy") == "no-referrer"
    assert "frame-ancestors 'none'" in headers.get("content-security-policy", "")

    # 2. Bundled console assets
    for path, expected_ct in [("/", "text/html"), ("/app.js", "text/javascript"), ("/app.css", "text/css")]:
        st, hdrs, body = c.raw_http("GET", path)
        assert st == 200, f"{path} returned {st}"
        assert expected_ct in hdrs.get("content-type", ""), f"{path} content-type={hdrs.get('content-type')}"
        assert len(body) > 100, f"{path} unexpectedly empty"
    _, _, html = c.raw_http("GET", "/")
    assert b"Simulation only" in html

    # 3. Auth boundaries across /api and /mcp
    c.overview(None, expected_status=401)
    c.overview("cmt_invalid_" + uid(), expected_status=401)
    c.overview(ctx.agent_a1, expected_status=403)
    c.command("agent_set", {"id": ctx.agent_a1_id, "enabled": True, "can_write": True, "send_mode": "review"},
              token=ctx.agent_a1, expected_status=403)
    c.rpc("tools/list", {}, token=None, expected_status=401)
    c.rpc("tools/list", {}, token="cmt_invalid_" + uid(), expected_status=401)
    c.rpc("tools/list", {}, token=ctx.owner_a, expected_status=403)

    # 4. Owner overview sign-in & workspace metadata
    ov_a = c.overview(ctx.owner_a)
    assert ov_a["workspace"] == "E2E Workspace A"
    agent_ids = {a["id"] for a in ov_a["agents"]}
    assert {ctx.agent_a1_id, ctx.agent_a2_id} <= agent_ids

    # 5. MCP initialize + tool contract discovery
    init = c.rpc(
        "initialize",
        {"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "comet-e2e", "version": "1"}},
        token=ctx.agent_a1,
    )
    assert init["protocolVersion"] == PROTOCOL
    assert "tools" in init["capabilities"]
    tools_list = c.rpc("tools/list", {}, token=ctx.agent_a1)["tools"]
    ctx.tools = {t["name"]: t["inputSchema"] for t in tools_list}
    missing = BASELINE_TOOLS - set(ctx.tools)
    assert not missing, f"Missing baseline MCP tools: {sorted(missing)}"
    leaked_owner = OWNER_ONLY_COMMANDS & set(ctx.tools)
    assert not leaked_owner, f"Owner-only tools exposed on MCP: {sorted(leaked_owner)}"
    for name, schema in ctx.tools.items():
        assert schema.get("additionalProperties") is False, f"{name} allows additionalProperties"
        assert set(schema.get("required", [])) <= set(schema.get("properties", {})), name
    # Owner commands are refused by name on /mcp.
    for forbidden in ("plan_decide", "agent_set", "delegation_set", "sender_save", "inbound_record"):
        c.mutate(forbidden, {"id": uid()}, token=ctx.agent_a1, error_exact="Unknown tool")

    # 6. Seeded workspace CLI check (`COMET_SEED=1`) in an isolated third workspace
    seeded = ctx.server.run_cli(["init", "E2E Seeded Check"], extra_env={"COMET_SEED": "1"})
    seeded_ov = c.overview(seeded["human_token"])
    assert len(seeded_ov["contacts"]) == 8, f"Expected 8 seeded contacts, got {len(seeded_ov['contacts'])}"
    suppressed = {p["name"] for p in seeded_ov["contacts"] if p["suppressed"]}
    assert suppressed == {"Avery Brooks", "Elena Park"}
    # Workspace A remains empty and unaffected by the seeded workspace.
    assert len(c.overview(ctx.owner_a)["contacts"]) == 0

    return (
        f"/health=200 + security headers, console assets served, auth 401/403 enforced, "
        f"MCP protocol={PROTOCOL} tools={len(ctx.tools)}, COMET_SEED=1 isolated (8 contacts)"
    )


def scenario_simulation_guardrails_and_senders(ctx: E2EContext) -> str:
    c = ctx.client
    for label, tok in [("A1", ctx.agent_a1), ("A2", ctx.agent_a2_token), ("B1", ctx.agent_b1)]:
        ident = c.call("identity", token=tok)
        assert ident["external_delivery"] is False, f"{label} external_delivery is not False"
        assert ident["transport"] == "simulation", f"{label} transport={ident['transport']}"
        senders = c.call("sender_list", token=tok)
        assert senders["external_delivery"] is False
        assert senders["live_senders"] == 0

    # Create simulated email + LinkedIn senders in Workspace A.
    email_sender = ctx.create_sender("Sim Email Desk", "email")
    linkedin_sender = ctx.create_sender("Sim LinkedIn Desk", "linkedin")
    ctx.state["email_sender"] = email_sender
    ctx.state["linkedin_sender"] = linkedin_sender

    # Refusals: enabling live unipile provider or supplying raw secret in credential_ref.
    err_live = c.command(
        "sender_save",
        {
            "name": "Blocked Live",
            "channel": "linkedin",
            "address": "fictional-live-handle",
            "provider": "unipile",
            "enabled": True,
        },
        token=ctx.owner_a,
        expected_status=400,
    )
    assert "Live providers are disabled" in err_live["error"]

    err_secret = c.command(
        "sender_save",
        {
            "name": "Bad Secret",
            "channel": "linkedin",
            "address": "fictional-bad-secret",
            "provider": "unipile",
            "enabled": False,
            "credential_ref": "sk_live_never_store_this",
        },
        token=ctx.owner_a,
        expected_status=400,
    )
    assert "Never supply the secret" in err_secret["error"]

    # Save disabled unipile sender with env: ref; stays disabled and hides env ref from agents.
    disabled_unipile = c.command(
        "sender_save",
        {
            "name": "Parked Unipile",
            "channel": "linkedin",
            "address": "fictional-parked-unipile",
            "provider": "unipile",
            "enabled": False,
            "credential_ref": "env:UNIPILE_FICTIONAL_KEY",
        },
        token=ctx.owner_a,
    )
    assert disabled_unipile["enabled"] is False
    ctx.state["disabled_unipile_sender"] = disabled_unipile

    listed = c.call("sender_list", token=ctx.agent_a1)
    assert listed["live_senders"] == 0 and listed["external_delivery"] is False
    by_id = {s["id"]: s for s in listed["senders"]}
    assert by_id[email_sender["id"]]["availability"] == "simulation_only"
    assert by_id[linkedin_sender["id"]]["availability"] == "simulation_only"
    assert by_id[disabled_unipile["id"]]["availability"] == "disabled"
    assert "UNIPILE_FICTIONAL_KEY" not in json.dumps(listed)

    agent_hist = c.call(
        "outreach_history",
        {"kind": "sender", "id": disabled_unipile["id"]},
        token=ctx.agent_a1,
    )
    assert "UNIPILE_FICTIONAL_KEY" not in json.dumps(agent_hist)
    owner_hist = c.command(
        "outreach_history",
        {"kind": "sender", "id": disabled_unipile["id"]},
        token=ctx.owner_a,
    )
    assert "UNIPILE_FICTIONAL_KEY" in json.dumps(owner_hist)

    return (
        "external_delivery=false, live_senders=0, enabled unipile refused, raw secret refused, "
        "disabled unipile env ref redacted from MCP reads"
    )


def scenario_isolated_identities_and_request_ids(ctx: E2EContext) -> str:
    c = ctx.client
    # 1. Concurrent identical request_id by Agent A1 creates exactly one contact.
    shared_key = "e2e-shared-" + uid()
    contact_email = fictional_email("idem-a1")
    payload_a1 = {"name": "Idempotent Ada", "email": contact_email, "company": "Northwind Fictional"}
    barrier = Barrier(6)

    def submit_a1(_: int) -> dict[str, Any]:
        barrier.wait(timeout=10)
        return c.mutate("contact_create", payload_a1, token=ctx.agent_a1, key=shared_key)

    with ThreadPoolExecutor(max_workers=6) as pool:
        results = list(pool.map(submit_a1, range(6)))
    assert len({r["id"] for r in results}) == 1, f"Duplicate contacts created: {results}"
    contact_a1 = results[0]

    # 2. Reusing same request_id by Agent A1 with mutated intent is refused.
    c.mutate(
        "contact_create",
        {**payload_a1, "notes": "Mutated intent"},
        token=ctx.agent_a1,
        key=shared_key,
        error_exact="Idempotency key belongs to a different intent",
    )

    # 3. Same request_id by Agent A2 (second isolated identity in SAME workspace) is an independent key!
    contact_a2 = c.mutate(
        "contact_create",
        {"name": "Independent Ben", "email": fictional_email("idem-a2"), "company": "Fictional Co"},
        token=ctx.agent_a2_token,
        key=shared_key,
    )
    assert contact_a2["id"] != contact_a1["id"]

    # 4. Same request_id by Agent B1 (different workspace) is completely isolated.
    contact_b1 = c.mutate(
        "contact_create",
        {"name": "Workspace B Cleo", "email": fictional_email("idem-b1"), "company": "Other Fictional"},
        token=ctx.agent_b1,
        key=shared_key,
    )
    assert contact_b1["id"] not in {contact_a1["id"], contact_a2["id"]}

    # 5. Refused call does NOT burn a request_id.
    recycled_key = "e2e-recycle-" + uid()
    c.mutate(
        "contact_create",
        {"name": "Bad Email", "email": "not-an-email"},
        token=ctx.agent_a1,
        key=recycled_key,
        error_contains="email",
    )
    contact_recycled = c.mutate(
        "contact_create",
        {"name": "Recovered Dana", "email": fictional_email("recovered")},
        token=ctx.agent_a1,
        key=recycled_key,
    )
    assert contact_recycled["version"] == 1

    # 6. Cross-identity unique-constraint collision under identical request_id (plan_save).
    aud = c.mutate(
        "audience_save",
        {"name": "Idem Audience", "contact_ids": [contact_a1["id"]]},
        token=ctx.agent_a1,
    )
    camp = c.mutate(
        "campaign_save",
        {"name": "Idem Campaign", "audience_id": aud["id"], "status": "active"},
        token=ctx.agent_a1,
    )
    plan_key = "e2e-plan-" + uid()
    plan_draft = {
        "campaign_id": camp["id"],
        "contact_id": contact_a1["id"],
        "contact_version": contact_a1["version"],
        "touches": [
            {
                "channel": "email",
                "sender_id": ctx.state["email_sender"]["id"],
                "subject": "Unique plan check",
                "body": "Hello from Agent A1",
                "due_at": "2031-05-01T14:00:00Z",
            }
        ],
    }
    p1 = c.mutate("plan_save", plan_draft, token=ctx.agent_a1, key=plan_key)
    assert c.mutate("plan_save", plan_draft, token=ctx.agent_a1, key=plan_key) == p1
    # Agent A2 using A1's plan_key is treated as a brand-new intent and hits uniqueness (not replay).
    c.mutate(
        "plan_save",
        plan_draft,
        token=ctx.agent_a2_token,
        key=plan_key,
        error_exact="A matching record already exists.",
    )

    # 7. Owner /api/command Idempotency-Key replay + conflict check.
    owner_key = "e2e-owner-" + uid()
    dec1 = c.command(
        "plan_decide",
        {"id": p1["id"], "version": p1["version"], "approve": True},
        token=ctx.owner_a,
        key=owner_key,
    )
    dec2 = c.command(
        "plan_decide",
        {"id": p1["id"], "version": p1["version"], "approve": True},
        token=ctx.owner_a,
        key=owner_key,
    )
    assert dec1 == dec2 and dec1["approval"] == "approved"
    c.command(
        "plan_decide",
        {"id": p1["id"], "version": p1["version"], "approve": False},
        token=ctx.owner_a,
        key=owner_key,
        expected_status=400,
    )

    # 8. Cross-workspace isolation (Workspace B sees/mutates nothing in Workspace A).
    for tool_name, args in [
        ("contact_context", {"id": contact_a1["id"]}),
        ("contact_context", {"email": contact_a1["email"]}),
        ("contact_reachability", {"contact_id": contact_a1["id"]}),
        ("audience_get", {"id": aud["id"]}),
        ("campaign_get", {"id": camp["id"]}),
        ("plan_get", {"id": p1["id"]}),
        ("outreach_history", {"kind": "plan", "id": p1["id"]}),
    ]:
        c.call(tool_name, args, token=ctx.agent_b1, error_exact=STALE_ERROR)
    c.mutate(
        "contact_update",
        {"id": contact_a1["id"], "version": contact_a1["version"], "notes": "Foreign tamper"},
        token=ctx.agent_b1,
        error_exact=STALE_ERROR,
    )
    c.command(
        "plan_decide",
        {"id": p1["id"], "version": p1["version"], "approve": False},
        token=ctx.owner_b,
        expected_status=400,
    )
    ov_b = json.dumps(c.overview(ctx.owner_b))
    for secret_id in (contact_a1["id"], contact_a2["id"], aud["id"], camp["id"], p1["id"]):
        assert secret_id not in ov_b, f"Workspace A id {secret_id} leaked into Workspace B overview"

    # Persist for post-restart replay test!
    ctx.state["restart_idem_key"] = shared_key
    ctx.state["restart_idem_payload"] = payload_a1
    ctx.state["restart_idem_result"] = contact_a1
    ctx.state["contact_b1"] = contact_b1

    return (
        "6-way concurrent replay=1 contact, per-identity request_id scoping across A1/A2/B1, "
        "refused key reusable, owner Idempotency-Key replay/conflict, zero Workspace A->B leakage"
    )


def scenario_alternate_schedules_and_holds(ctx: E2EContext) -> str:
    c = ctx.client
    email_sender = ctx.state["email_sender"]
    linkedin_sender = ctx.state["linkedin_sender"]

    # Create two distinct contacts in one campaign with completely independent schedules.
    us_contact = ctx.create_contact("Elena East", company="Hudson Fictional")
    jp_contact = ctx.create_contact("Kenji Tokyo", company="Kanto Fictional")

    # Owner attaches a LinkedIn address to jp_contact -> increments version & updates reachability.
    addr_res = c.command(
        "contact_address_set",
        {
            "contact_id": jp_contact["id"],
            "version": jp_contact["version"],
            "channel": "linkedin",
            "address": "fictional-kenji-tokyo",
        },
        token=ctx.owner_a,
    )
    assert addr_res["version"] == jp_contact["version"] + 1
    reach = c.call("contact_reachability", {"contact_id": jp_contact["id"]}, token=ctx.agent_a1)
    assert reach["addresses"]["email"] == jp_contact["email"]
    assert reach["addresses"]["linkedin"] == "fictional-kenji-tokyo"
    jp_version = reach["version"]

    audience = c.mutate(
        "audience_save",
        {"name": "Multi-Schedule Cohort", "contact_ids": [us_contact["id"], jp_contact["id"]]},
        token=ctx.agent_a1,
    )
    campaign = c.mutate(
        "campaign_save",
        {
            "name": "Alternate Schedules Pilot",
            "audience_id": audience["id"],
            "brief": "Agent chooses independent cadence, channels, and hours per person.",
            "status": "active",
        },
        token=ctx.agent_a1,
    )

    # 1. Plan preview: past touch, out-of-window touch, excluded-weekday + after-stop_at touch.
    preview_draft = {
        "campaign_id": campaign["id"],
        "contact_id": us_contact["id"],
        "contact_version": us_contact["version"],
        "time_zone": "America/New_York",
        "window_start": "09:00",
        "window_end": "17:00",
        "weekdays": [1, 2, 3, 4, 5],
        "stop_on": ["meeting"],
        "stop_at": "2031-03-06T00:00:00Z",
        "touches": [
            {
                "channel": "email",
                "sender_id": email_sender["id"],
                "subject": "Past touch",
                "body": "Past check",
                "due_at": "2020-01-06T15:00:00Z",
            },
            {
                # 2031-03-04 07:30 EST = 12:30Z -> outside 09:00-17:00 America/New_York
                "channel": "email",
                "sender_id": email_sender["id"],
                "subject": "Early morning",
                "body": "Before window check",
                "due_at": "2031-03-04T12:30:00Z",
            },
            {
                # 2031-03-08 (Saturday, isodow=6) 23:30 UTC = 18:30 EST -> excluded weekday, outside window, after stop_at
                "channel": "email",
                "sender_id": email_sender["id"],
                "subject": "Weekend late",
                "body": "Weekend check",
                "due_at": "2031-03-08T23:30:00Z",
            },
        ],
    }
    seen = c.call("plan_preview", preview_draft, token=ctx.agent_a1)
    assert seen["saved"] is False and seen["id"] is None
    t_past, t_early, t_weekend = seen["touches"]
    assert "due in the past" in t_past["warnings"]
    assert t_early["local_time"] == "2031-03-04 07:30"
    assert t_early["warnings"] == ["outside the sending window"]
    assert set(t_weekend["warnings"]) == {
        "outside the sending window",
        "on an excluded weekday",
        "after stop_at",
    }
    assert c.call("plan_list", {"campaign_id": campaign["id"]}, token=ctx.agent_a1)["plans"] == []

    # 2. Schedule A (US East weekday email cadence, 2 touches, stop_on includes meeting).
    sched_a = c.mutate(
        "plan_save",
        {
            "campaign_id": campaign["id"],
            "contact_id": us_contact["id"],
            "contact_version": us_contact["version"],
            "time_zone": "America/New_York",
            "window_start": "09:00",
            "window_end": "17:00",
            "weekdays": [1, 2, 3, 4, 5],
            "stop_on": ["meeting"],
            "stop_at": "2031-06-01T00:00:00Z",
            "touches": [
                {
                    "channel": "email",
                    "sender_id": email_sender["id"],
                    "subject": "US Intro",
                    "body": "Hello Elena, sharing the overview.",
                    "due_at": "2031-04-07T14:00:00Z",
                },
                {
                    "channel": "email",
                    "sender_id": email_sender["id"],
                    "subject": "US Follow-up",
                    "body": "Checking in on the overview.",
                    "due_at": "2031-04-10T15:30:00Z",
                },
            ],
        },
        token=ctx.agent_a1,
    )
    assert sched_a["time_zone"] == "America/New_York"
    assert sched_a["stop_on"] == ["reply", "opt_out", "suppressed", "meeting"]
    assert sched_a["approval"] == "pending"

    # 3. Schedule B (Tokyo Tue/Thu multi-channel LinkedIn + email cadence, stop_on includes bounce).
    sched_b = c.mutate(
        "plan_save",
        {
            "campaign_id": campaign["id"],
            "contact_id": jp_contact["id"],
            "contact_version": jp_version,
            "time_zone": "Asia/Tokyo",
            "window_start": "10:00",
            "window_end": "18:30",
            "weekdays": [4, 2],  # server sorts & deduplicates -> [2, 4]
            "stop_on": ["bounce"],
            "touches": [
                {
                    "channel": "linkedin",
                    "sender_id": linkedin_sender["id"],
                    "body": "Hi Kenji, connecting here first.",
                    "due_at": "2031-04-08T02:00:00Z",
                },
                {
                    "channel": "email",
                    "sender_id": email_sender["id"],
                    "subject": "Follow-up note",
                    "body": "Following up via email in Tokyo hours.",
                    "due_at": "2031-04-10T05:00:00Z",
                },
            ],
        },
        token=ctx.agent_a1,
    )
    assert sched_b["time_zone"] == "Asia/Tokyo"
    assert sched_b["weekdays"] == [2, 4]
    assert sched_b["stop_on"] == ["reply", "opt_out", "suppressed", "bounce"]
    assert [t["channel"] for t in sched_b["touches"]] == ["linkedin", "email"]
    assert sched_b["touches"][0]["recipient"] == "fictional-kenji-tokyo"
    assert sched_b["touches"][1]["recipient"] == jp_contact["email"]

    # 4. Owner approves both independent schedules.
    sched_a = c.command(
        "plan_decide",
        {"id": sched_a["id"], "version": sched_a["version"], "approve": True},
        token=ctx.owner_a,
    )
    sched_b = c.command(
        "plan_decide",
        {"id": sched_b["id"], "version": sched_b["version"], "approve": True},
        token=ctx.owner_a,
    )
    assert sched_a["approval"] == "approved" and sched_b["approval"] == "approved"

    # 5. Revising Schedule B invalidates ONLY Schedule B; Schedule A stays approved.
    sched_b_v2 = c.mutate(
        "plan_save",
        {
            "id": sched_b["id"],
            "version": sched_b["version"],
            "contact_version": jp_version,
            "touches": [
                {
                    "id": sched_b["touches"][0]["id"],
                    "channel": "linkedin",
                    "sender_id": linkedin_sender["id"],
                    "body": "Hi Kenji, revised intro note.",
                    "due_at": "2031-04-08T02:30:00Z",
                },
                {
                    "id": sched_b["touches"][1]["id"],
                    "channel": "email",
                    "sender_id": email_sender["id"],
                    "subject": "Follow-up note",
                    "body": "Following up via email in Tokyo hours.",
                    "due_at": "2031-04-10T05:00:00Z",
                },
            ],
        },
        token=ctx.agent_a1,
    )
    assert sched_b_v2["approval"] == "invalidated"
    assert c.call("plan_get", {"id": sched_b["id"]}, token=ctx.agent_a1)["decisions"][0]["invalidated_reason"] == "content changed"
    assert c.call("plan_get", {"id": sched_a["id"]}, token=ctx.agent_a1)["approval"] == "approved"
    # Re-approve Schedule B v2.
    sched_b = c.command(
        "plan_decide",
        {"id": sched_b_v2["id"], "version": sched_b_v2["version"], "approve": True},
        token=ctx.owner_a,
    )
    assert sched_b["approval"] == "approved"

    # 6. Agent pause/resume preserves approval; Owner pause sets owner_hold blocking both A1 & A2.
    paused_by_a1 = c.mutate(
        "plan_save",
        {"id": sched_b["id"], "version": sched_b["version"], "status": "paused"},
        token=ctx.agent_a1,
    )
    assert paused_by_a1["approval"] == "approved"
    assert c.call("plan_get", {"id": sched_b["id"]}, token=ctx.agent_a1)["owner_hold"] is False
    resumed_by_a2 = c.mutate(
        "plan_save",
        {"id": sched_b["id"], "version": paused_by_a1["version"], "status": "active"},
        token=ctx.agent_a2_token,
    )
    assert resumed_by_a2["approval"] == "approved"

    owner_held = c.command(
        "plan_save",
        {"id": sched_b["id"], "version": resumed_by_a2["version"], "status": "paused"},
        token=ctx.owner_a,
    )
    assert c.call("plan_get", {"id": sched_b["id"]}, token=ctx.agent_a1)["owner_hold"] is True
    for tok in (ctx.agent_a1, ctx.agent_a2_token):
        c.mutate(
            "plan_save",
            {"id": sched_b["id"], "version": owner_held["version"], "status": "active"},
            token=tok,
            error_exact="An owner paused this plan. Only an owner can resume it.",
        )
    sched_b = c.command(
        "plan_save",
        {"id": sched_b["id"], "version": owner_held["version"], "status": "active"},
        token=ctx.owner_a,
    )
    assert sched_b["status"] == "active" and sched_b["approval"] == "approved"
    assert c.call("plan_get", {"id": sched_b["id"]}, token=ctx.agent_a1)["owner_hold"] is False

    # 7. Append-only outreach_history shows all saved plan versions in descending order.
    hist = c.call("outreach_history", {"kind": "plan", "id": sched_b["id"], "limit": 10}, token=ctx.agent_a1)
    assert [v["version"] for v in hist["versions"]] == [6, 5, 4, 3, 2, 1]

    ctx.state["sched_a"] = sched_a
    ctx.state["sched_b"] = sched_b
    ctx.state["us_contact"] = us_contact
    ctx.state["jp_contact"] = jp_contact
    ctx.state["multi_campaign"] = campaign

    return (
        "plan_preview warnings verified without persistence; Schedule A (America/New_York email) & "
        "Schedule B (Asia/Tokyo linkedin+email) independently approved, revised, agent-paused, "
        "owner-held/resumed, 6 append-only history versions"
    )


def scenario_process_restart_durability_and_wakeups(ctx: E2EContext) -> str:
    c = ctx.client
    # Record Agent A2's event cursor BEFORE pre-restart mutations and process restart.
    cursor_before_restart = c.call("events_since", {"after": 0, "limit": 100}, token=ctx.agent_a2_token)["cursor"]
    while True:
        nxt = c.call("events_since", {"after": cursor_before_restart, "limit": 100}, token=ctx.agent_a2_token)
        if not nxt["events"]:
            break
        cursor_before_restart = nxt["cursor"]
    ctx.state["a2_pre_restart_cursor"] = cursor_before_restart

    # Create pre-restart durable records: goal, business record, pending one-off message, due/future wakeups.
    us_contact = ctx.state["us_contact"]
    goal = c.mutate(
        "goal_save",
        {"title": "Persist across restart", "notes": "Verify durability after SIGINT restart"},
        token=ctx.agent_a1,
    )
    deal = c.mutate(
        "record_save",
        {
            "kind": "deal",
            "title": "Restart Durability Deal",
            "stage": "Evaluating",
            "contact_ids": [us_contact["id"]],
            "properties": {"fictional_seats": 25},
        },
        token=ctx.agent_a1,
    )
    pending_msg = c.mutate(
        "message_send",
        {
            "contact_id": us_contact["id"],
            "version": us_contact["version"],
            "subject": "Pre-restart review item",
            "body": "Should remain pending across server restart.",
        },
        token=ctx.agent_a1,
    )
    assert pending_msg["status"] == "pending"

    now = datetime.now(timezone.utc)
    due_wake = c.mutate(
        "wake_schedule",
        {
            "due_at": (now - timedelta(seconds=2)).isoformat(),
            "reason": "Resume after restart",
            "contact_id": us_contact["id"],
        },
        token=ctx.agent_a1,
    )
    future_wake = c.mutate(
        "wake_schedule",
        {"due_at": (now + timedelta(hours=12)).isoformat(), "reason": "Later check-in"},
        token=ctx.agent_a1,
    )

    # Prepare a dedicated approved 2-touch plan authored by `dispatch_agent` (whose permissions stay
    # untouched during subsequent agent_a1/agent_a2 permission and revocation tests) whose Touch 1
    # becomes due DURING the restart. Dedicated sender avoids 1-minute sender pacing once delivery worker lands.
    dispatch_contact = ctx.create_contact("Morgan Dispatch", token=ctx.dispatch_agent_token, company="Dispatch Fictional")
    dispatch_sender = ctx.create_sender("Sim Dispatch Desk", "email")
    dispatch_aud = c.mutate(
        "audience_save",
        {"name": "Post-Restart Dispatch Cohort", "contact_ids": [dispatch_contact["id"]]},
        token=ctx.dispatch_agent_token,
    )
    dispatch_camp = c.mutate(
        "campaign_save",
        {"name": "Post-Restart Dispatch Campaign", "audience_id": dispatch_aud["id"], "status": "active"},
        token=ctx.dispatch_agent_token,
    )
    touch1_due = datetime.now(timezone.utc) + timedelta(seconds=3)
    touch2_due = touch1_due + timedelta(hours=2)
    dispatch_plan = c.mutate(
        "plan_save",
        {
            "campaign_id": dispatch_camp["id"],
            "contact_id": dispatch_contact["id"],
            "contact_version": dispatch_contact["version"],
            "touches": [
                {
                    "channel": "email",
                    "sender_id": dispatch_sender["id"],
                    "subject": "Post-restart Touch 1",
                    "body": "Scheduled before disconnect; due during/after restart.",
                    "due_at": touch1_due.isoformat(),
                },
                {
                    "channel": "email",
                    "sender_id": dispatch_sender["id"],
                    "subject": "Follow-up Touch 2",
                    "body": "Must be cancelled if a simulated reply arrives.",
                    "due_at": touch2_due.isoformat(),
                },
            ],
        },
        token=ctx.dispatch_agent_token,
    )
    dispatch_plan = c.command(
        "plan_decide",
        {"id": dispatch_plan["id"], "version": dispatch_plan["version"], "approve": True},
        token=ctx.owner_a,
    )
    assert dispatch_plan["approval"] == "approved"
    assert dispatch_plan["touches"][0]["delivery_id"] is None

    # Agent disconnects -> real graceful SIGINT stop -> wait until Touch 1 is due -> start fresh PID.
    pause = max(0.5, (touch1_due - datetime.now(timezone.utc)).total_seconds() + 0.5)
    old_pid, new_pid = ctx.server.restart(pause_seconds=pause)

    # Verify post-restart health, simulation mode, and complete state preservation.
    st, _, _ = c.raw_http("GET", "/health")
    assert st == 200
    assert c.call("identity", token=ctx.agent_a1)["external_delivery"] is False

    ov_after = c.overview(ctx.owner_a)
    assert any(g["id"] == goal["id"] for g in ov_after["goals"])
    assert any(r["id"] == deal["id"] for r in ov_after["records"])
    assert any(a["id"] == pending_msg["id"] and a["status"] == "pending" for a in ov_after["actions"])

    # Approved plans & history survived restart intact.
    for key_name in ("sched_a", "sched_b"):
        saved = ctx.state[key_name]
        got = c.call("plan_get", {"id": saved["id"]}, token=ctx.agent_a1)
        assert got["approval"] == "approved"
        assert got["version"] == saved["version"]
        assert len(got["touches"]) == 2

    # Pre-restart request_id still replays exact original response & still rejects changed intent.
    replayed = c.mutate(
        "contact_create",
        ctx.state["restart_idem_payload"],
        token=ctx.agent_a1,
        key=ctx.state["restart_idem_key"],
    )
    assert replayed == ctx.state["restart_idem_result"]
    c.mutate(
        "contact_create",
        {**ctx.state["restart_idem_payload"], "notes": "Post-restart tamper"},
        token=ctx.agent_a1,
        key=ctx.state["restart_idem_key"],
        error_exact="Idempotency key belongs to a different intent",
    )

    # Pre-restart due wakeup is claimable ONLY by Agent A1, leased exclusively, and completed cleanly.
    assert c.mutate("wake_claim", {}, token=ctx.agent_a2_token)["wakeups"] == []
    assert c.mutate("wake_claim", {}, token=ctx.agent_b1)["wakeups"] == []
    claimed = c.mutate("wake_claim", {}, token=ctx.agent_a1)["wakeups"]
    claimed_ids = [w["id"] for w in claimed]
    assert due_wake["id"] in claimed_ids and future_wake["id"] not in claimed_ids
    leased = next(w for w in claimed if w["id"] == due_wake["id"])
    # Second claim sees nothing while leased.
    assert due_wake["id"] not in [w["id"] for w in c.mutate("wake_claim", {}, token=ctx.agent_a1)["wakeups"]]
    # Wrong lease_id rejected.
    c.mutate(
        "wake_complete",
        {"id": due_wake["id"], "lease_id": uid()},
        token=ctx.agent_a1,
        error_exact=STALE_ERROR,
    )
    c.mutate(
        "wake_complete",
        {"id": due_wake["id"], "lease_id": leased["lease_id"]},
        token=ctx.agent_a1,
    )
    remaining = [w["id"] for w in c.call("wake_list", {}, token=ctx.agent_a1)["wakeups"]]
    assert due_wake["id"] not in remaining and future_wake["id"] in remaining

    ctx.state["pending_msg"] = pending_msg
    ctx.state["dispatch_contact"] = dispatch_contact
    ctx.state["dispatch_plan"] = dispatch_plan

    return (
        f"graceful SIGINT restart (PID {old_pid} -> {new_pid}), /health=200, "
        "approved plans/goals/deals/pending action/request_id replay preserved, "
        "pre-restart due wakeup claimed & completed exclusively by Agent A1"
    )


def scenario_simulation_and_replies(ctx: E2EContext) -> str:
    c = ctx.client
    us_contact = ctx.state["us_contact"]
    jp_contact = ctx.state["jp_contact"]
    pending_msg = ctx.state["pending_msg"]

    # 1. Approve pre-restart pending one-off message -> simulated in delivery_history.
    approved_msg = c.command(
        "approval_decide",
        {"id": pending_msg["id"], "approve": True},
        token=ctx.owner_a,
    )
    assert approved_msg["status"] == "simulated"
    assert c.call("message_status", {"id": pending_msg["id"]}, token=ctx.agent_a1)["status"] == "simulated"

    # 2. Allow mode autonomous one-off simulation, then restore review mode.
    c.command(
        "agent_set",
        {"id": ctx.agent_a1_id, "enabled": True, "can_write": True, "can_publish": True, "send_mode": "allow"},
        token=ctx.owner_a,
    )
    try:
        auto_msg = c.mutate(
            "message_send",
            {
                "contact_id": us_contact["id"],
                "version": us_contact["version"],
                "subject": "Allow-mode simulation",
                "body": "Recorded immediately as simulated without external delivery.",
            },
            token=ctx.agent_a1,
        )
        assert auto_msg["status"] == "simulated"

        # 3. Simulated newsletter edition with subscription opt-in, ceiling enforcement, and opt-out.
        topic = "e2e-pilot-" + uid()[:6]
        for person in (us_contact, jp_contact):
            c.command(
                "subscription_set",
                {
                    "contact_id": person["id"],
                    "topic": topic,
                    "subscribed": True,
                    "evidence": "Fictional E2E opt-in form",
                },
                token=ctx.owner_a,
            )
        assert c.call("newsletter_audience", {"topic": topic}, token=ctx.agent_a1)["eligible"] == 2
        # Ceiling violation rolls back atomically.
        c.mutate(
            "newsletter_publish",
            {"topic": topic, "subject": "Too narrow", "body": "Rollback", "max_recipients": 1},
            token=ctx.agent_a1,
            error_contains="exceeds requested limit",
        )
        # Switch back to review so we can verify pending edition cancellation on agent unsubscribe.
        c.command(
            "agent_set",
            {"id": ctx.agent_a1_id, "enabled": True, "can_write": True, "can_publish": True, "send_mode": "review"},
            token=ctx.owner_a,
        )
        ed_key = "e2e-ed-" + uid()
        edition = c.mutate(
            "newsletter_publish",
            {"topic": topic, "subject": "Pilot Digest", "body": "Simulated edition body.", "max_recipients": 2},
            token=ctx.agent_a1,
            key=ed_key,
        )
        assert c.mutate(
            "newsletter_publish",
            {"topic": topic, "subject": "Pilot Digest", "body": "Simulated edition body.", "max_recipients": 2},
            token=ctx.agent_a1,
            key=ed_key,
        ) == edition
        assert edition["recipients"] == 2 and edition["status"] == "pending"

        # Agent unsubscribes jp_contact -> cancels jp_contact's pending edition item.
        unsub = c.mutate(
            "subscription_set",
            {"contact_id": jp_contact["id"], "topic": topic, "subscribed": False},
            token=ctx.agent_a1,
        )
        assert unsub["cancelled"] == 1
        # Approve us_contact's pending edition item.
        us_actions = c.call("contact_context", {"id": us_contact["id"]}, token=ctx.agent_a1)["actions"]
        ed_pending = next(a for a in us_actions if a["status"] == "pending")
        c.command("approval_decide", {"id": ed_pending["id"], "approve": True}, token=ctx.owner_a)
        ed_status = c.call("newsletter_status", {"id": edition["id"]}, token=ctx.agent_a1)
        assert (ed_status["simulated"], ed_status["cancelled"]) == (1, 1)
    finally:
        c.command(
            "agent_set",
            {"id": ctx.agent_a1_id, "enabled": True, "can_write": True, "can_publish": False, "send_mode": "review"},
            token=ctx.owner_a,
        )

    # Verify unified delivery_history contains both one_off and edition simulated records.
    history = c.call("delivery_history", {"contact_id": us_contact["id"], "limit": 20}, token=ctx.agent_a1)
    sources = {row["source"] for row in history["deliveries"]}
    assert {"one_off", "edition"} <= sources
    assert all(row["status"] == "simulated" for row in history["deliveries"] if row["source"] in {"one_off", "edition"})

    # 4. Simulated reply (`inbound_record`) cancels pending one-off message & invalidates approved plan.
    reply_contact = ctx.create_contact("Sora Reply", company="Echo Fictional")
    c.mutate(
        "memory_add",
        {
            "contact_id": reply_contact["id"],
            "category": "observation",
            "text": "Asked for Q3 follow-up window",
            "source": "Fictional discovery call",
        },
        token=ctx.agent_a1,
    )
    reply_pending = c.mutate(
        "message_send",
        {
            "contact_id": reply_contact["id"],
            "version": reply_contact["version"],
            "subject": "Pending before reply",
            "body": "Must be cancelled when reply arrives.",
        },
        token=ctx.agent_a1,
    )
    reply_aud = c.mutate(
        "audience_save",
        {"name": "Reply Test Audience", "contact_ids": [reply_contact["id"]]},
        token=ctx.agent_a1,
    )
    reply_camp = c.mutate(
        "campaign_save",
        {"name": "Reply Test Campaign", "audience_id": reply_aud["id"], "status": "active"},
        token=ctx.agent_a1,
    )
    reply_plan = c.mutate(
        "plan_save",
        {
            "campaign_id": reply_camp["id"],
            "contact_id": reply_contact["id"],
            "contact_version": reply_contact["version"],
            "touches": [
                {
                    "channel": "email",
                    "sender_id": ctx.state["email_sender"]["id"],
                    "subject": "Scheduled follow-up 1",
                    "body": "Future touch 1",
                    "due_at": "2031-07-01T14:00:00Z",
                },
                {
                    "channel": "email",
                    "sender_id": ctx.state["email_sender"]["id"],
                    "subject": "Scheduled follow-up 2",
                    "body": "Future touch 2",
                    "due_at": "2031-07-04T14:00:00Z",
                },
            ],
        },
        token=ctx.agent_a1,
    )
    reply_plan = c.command(
        "plan_decide",
        {"id": reply_plan["id"], "version": reply_plan["version"], "approve": True},
        token=ctx.owner_a,
    )
    assert reply_plan["approval"] == "approved"

    reply_body = "CONFIDENTIAL_FICTIONAL_REPLY_BODY: Please cancel the follow-up."
    c.command(
        "inbound_record",
        {"contact_id": reply_contact["id"], "body": reply_body},
        token=ctx.owner_a,
    )

    # Pending message is cancelled; approving it fails with 400; stale send is refused.
    assert c.call("message_status", {"id": reply_pending["id"]}, token=ctx.agent_a1)["status"] == "cancelled"
    c.command(
        "approval_decide",
        {"id": reply_pending["id"], "approve": True},
        token=ctx.owner_a,
        expected_status=400,
    )
    c.mutate(
        "message_send",
        {
            "contact_id": reply_contact["id"],
            "version": reply_contact["version"],
            "subject": "Stale send",
            "body": "Must be rejected after reply version bump.",
        },
        token=ctx.agent_a1,
        error_contains="stale",
    )

    # Approved plan is immediately invalidated on reply (`contact changed`).
    got_reply_plan = c.call("plan_get", {"id": reply_plan["id"]}, token=ctx.agent_a1)
    assert got_reply_plan["approval"] == "invalidated"
    assert got_reply_plan["decisions"][0]["invalidated_reason"] == "contact changed"

    # Contact context preserves memory evidence and surfaces `message.inbound`.
    ctx_after = c.call("contact_context", {"id": reply_contact["id"]}, token=ctx.agent_a1)
    assert ctx_after["contact"]["version"] == reply_contact["version"] + 1
    assert "message.inbound" in [e["kind"] for e in ctx_after["events"]]
    assert "Fictional discovery call" in json.dumps(ctx_after)

    # Record a second reply on another contact so we can verify multi-page reply_list cursor resumption.
    c.command(
        "inbound_record",
        {"contact_id": jp_contact["id"], "body": "Second fictional reply for cursor paging."},
        token=ctx.owner_a,
    )
    replies_p1 = c.call("reply_list", {"after": 0, "limit": 1}, token=ctx.agent_a1)
    assert len(replies_p1["replies"]) == 1
    assert replies_p1["replies"][0]["body"] == reply_body
    assert replies_p1["replies"][0]["source"] == "owner simulation"
    replies_p2 = c.call("reply_list", {"after": replies_p1["cursor"], "limit": 10}, token=ctx.agent_a1)
    assert len(replies_p2["replies"]) == 1
    assert replies_p2["replies"][0]["id"] > replies_p1["replies"][0]["id"]
    ctx.capabilities["reply_ingestion"] = replies_p1["ingestion"]

    return (
        "one-off review & allow simulations, newsletter edition opt-in/ceiling/opt-out, "
        "inbound_record cancelled pending action & invalidated approved plan (reason='contact changed'), "
        f"reply_list cursor paging verified (ingestion={replies_p1['ingestion']!r})"
    )


def scenario_revocation_and_delegation(ctx: E2EContext) -> str:
    c = ctx.client

    def restore_all() -> None:
        c.command(
            "agent_set",
            {"id": ctx.agent_a1_id, "enabled": True, "can_write": True, "can_publish": False, "send_mode": "review"},
            token=ctx.owner_a,
        )
        c.command(
            "agent_set",
            {"id": ctx.agent_a2_id, "enabled": True, "can_write": True, "can_publish": False, "send_mode": "review"},
            token=ctx.owner_a,
        )

    try:
        # 1. Direct owner revocation of Agent A1 immediately revokes access, cancels pending msg, invalidates approved plan.
        rev_contact = ctx.create_contact("Tessa Revoke", company="Revoke Fictional")
        rev_pending = c.mutate(
            "message_send",
            {
                "contact_id": rev_contact["id"],
                "version": rev_contact["version"],
                "subject": "Pending before owner revocation",
                "body": "Must cancel on disable.",
            },
            token=ctx.agent_a1,
        )
        rev_aud = c.mutate(
            "audience_save",
            {"name": "Revoke Cohort", "contact_ids": [rev_contact["id"]]},
            token=ctx.agent_a1,
        )
        rev_camp = c.mutate(
            "campaign_save",
            {"name": "Revoke Campaign", "audience_id": rev_aud["id"], "status": "active"},
            token=ctx.agent_a1,
        )
        rev_plan = c.mutate(
            "plan_save",
            {
                "campaign_id": rev_camp["id"],
                "contact_id": rev_contact["id"],
                "contact_version": rev_contact["version"],
                "touches": [
                    {
                        "channel": "email",
                        "sender_id": ctx.state["email_sender"]["id"],
                        "subject": "Revocation plan check",
                        "body": "Approval must void when author is disabled.",
                        "due_at": "2031-08-01T12:00:00Z",
                    }
                ],
            },
            token=ctx.agent_a1,
        )
        rev_plan = c.command(
            "plan_decide",
            {"id": rev_plan["id"], "version": rev_plan["version"], "approve": True},
            token=ctx.owner_a,
        )
        assert rev_plan["approval"] == "approved"

        # Disable Agent A1 -> immediate 401 on /mcp!
        c.command(
            "agent_set",
            {"id": ctx.agent_a1_id, "enabled": False, "can_write": True, "send_mode": "review"},
            token=ctx.owner_a,
        )
        c.rpc("tools/list", {}, token=ctx.agent_a1, expected_status=401)
        c.rpc("tools/call", {"name": "identity", "arguments": {}}, token=ctx.agent_a1, expected_status=401)

        # Agent A2 observes cancelled pending message & invalidated plan approval.
        assert c.call("message_status", {"id": rev_pending["id"]}, token=ctx.agent_a2_token)["status"] == "cancelled"
        got_rev_plan = c.call("plan_get", {"id": rev_plan["id"]}, token=ctx.agent_a2_token)
        assert got_rev_plan["approval"] == "invalidated"
        assert got_rev_plan["decisions"][0]["invalidated_reason"] == "agent permissions changed"

        # Re-enabling Agent A1 restores MCP access without resurrecting cancelled work.
        c.command(
            "agent_set",
            {"id": ctx.agent_a1_id, "enabled": True, "can_write": True, "send_mode": "review"},
            token=ctx.owner_a,
        )
        assert c.call("identity", token=ctx.agent_a1)["id"] == ctx.agent_a1_id
        assert c.call("message_status", {"id": rev_pending["id"]}, token=ctx.agent_a1)["status"] == "cancelled"
        assert c.call("plan_get", {"id": rev_plan["id"]}, token=ctx.agent_a1)["approval"] == "invalidated"

        # 2. Delegated administration: grant, delegate disable/enable, ceiling enforcement, revoke delegation.
        c.mutate(
            "agent_admin_set",
            {"id": ctx.agent_a2_id, "enabled": False},
            token=ctx.agent_a1,
            error_exact="An owner has not delegated this agent to you",
        )
        c.command(
            "delegation_set",
            {"admin_id": ctx.agent_a1_id, "agent_id": ctx.agent_a2_id, "active": True},
            token=ctx.owner_a,
        )
        assert c.call("identity", token=ctx.agent_a1)["administers"] == [ctx.agent_a2_id]
        agents_by_id = {a["id"]: a for a in c.call("agent_list", {}, token=ctx.agent_a1)["agents"]}
        assert agents_by_id[ctx.agent_a2_id]["administered_by"] == [ctx.agent_a1_id]

        # Delegate disables A2 -> immediate 401 and cancels A2's pending message.
        a2_pending = c.mutate(
            "message_send",
            {
                "contact_id": rev_contact["id"],
                "version": rev_contact["version"],
                "subject": "A2 pending before delegate disable",
                "body": "Must cancel on delegated disable.",
            },
            token=ctx.agent_a2_token,
        )
        c.mutate("agent_admin_set", {"id": ctx.agent_a2_id, "enabled": False}, token=ctx.agent_a1)
        c.rpc("tools/list", {}, token=ctx.agent_a2_token, expected_status=401)
        assert c.call("message_status", {"id": a2_pending["id"]}, token=ctx.agent_a1)["status"] == "cancelled"

        # Delegate cannot escalate beyond own authority, edit self, or edit foreign agent.
        c.mutate(
            "agent_admin_set",
            {"id": ctx.agent_a2_id, "send_mode": "allow"},
            token=ctx.agent_a1,
            error_exact="You cannot grant more send_mode than you hold",
        )
        c.mutate(
            "agent_admin_set",
            {"id": ctx.agent_a1_id, "send_mode": "deny"},
            token=ctx.agent_a1,
            error_exact="An agent cannot change its own permissions",
        )
        c.mutate(
            "agent_admin_set",
            {"id": ctx.agent_b1_id, "enabled": False},
            token=ctx.agent_a1,
            error_exact="An owner has not delegated this agent to you",
        )

        # Delegate re-enables A2 -> works again; owner ceiling outranks delegate.
        c.mutate("agent_admin_set", {"id": ctx.agent_a2_id, "enabled": True}, token=ctx.agent_a1)
        assert c.call("identity", token=ctx.agent_a2_token)["id"] == ctx.agent_a2_id
        c.command(
            "agent_set",
            {"id": ctx.agent_a2_id, "enabled": True, "can_write": True, "send_mode": "deny"},
            token=ctx.owner_a,
        )
        c.mutate(
            "agent_admin_set",
            {"id": ctx.agent_a2_id, "send_mode": "review"},
            token=ctx.agent_a1,
            error_exact="An owner limited send_mode for this agent. Only an owner can raise it.",
        )

        # Owner revokes delegation -> immediate refusal.
        c.command(
            "delegation_set",
            {"admin_id": ctx.agent_a1_id, "agent_id": ctx.agent_a2_id, "active": False},
            token=ctx.owner_a,
        )
        c.mutate(
            "agent_admin_set",
            {"id": ctx.agent_a2_id, "enabled": False},
            token=ctx.agent_a1,
            error_exact="An owner has not delegated this agent to you",
        )
    finally:
        restore_all()

    return (
        "owner disable -> immediate 401, cancelled pending action & invalidated plan approval; "
        "delegated disable/re-enable, escalation guard, owner ceiling precedence, delegation revocation"
    )


def scenario_ordered_event_resumption_and_watcher(ctx: E2EContext) -> str:
    c = ctx.client
    start_cursor = ctx.state["a2_pre_restart_cursor"]

    # Second client (Agent A2) resumes from its pre-restart cursor with small pages (limit=3).
    seen_ids: list[int] = []
    events: list[dict[str, Any]] = []
    cursor = start_cursor
    rounds = 0
    while True:
        page = c.call("events_since", {"after": cursor, "limit": 3}, token=ctx.agent_a2_token)
        batch = page["events"]
        if not batch:
            assert page["cursor"] == cursor
            break
        for ev in batch:
            assert ev["id"] > cursor, f"Non-monotonic event id {ev['id']} <= {cursor}"
            cursor = ev["id"]
            seen_ids.append(ev["id"])
            events.append(ev)
        assert page["cursor"] == cursor
        rounds += 1
        assert rounds < 500, "events_since pagination did not terminate"

    # Strict ordering, zero duplicates, zero Workspace B leakage.
    assert seen_ids == sorted(seen_ids) and len(seen_ids) == len(set(seen_ids))
    assert len(events) >= 15, f"Expected substantial resumed event stream, got {len(events)}"
    contact_b1_id = ctx.state["contact_b1"]["id"]
    assert contact_b1_id not in json.dumps(events), "Workspace B contact leaked into Workspace A events"

    kinds = [e["kind"] for e in events]
    expected_kinds = [
        "goal.saved",
        "record.created",
        "wake.scheduled",
        "wake.claimed",
        "wake.completed",
        "message.approved",
        "message.simulated",
        "newsletter.edition",
        "message.inbound",
        "message.cancelled",
        "plan.approval_invalidated",
        "agent.delegated",
        "agent.permissions",
        "agent.delegation_revoked",
    ]
    for kind in expected_kinds:
        assert kind in kinds, f"Expected event kind {kind!r} missing from resumed stream: {set(kinds)}"

    # Causal order checks across restart and workflows.
    assert kinds.index("wake.scheduled") < kinds.index("wake.claimed") < kinds.index("wake.completed")
    assert kinds.index("agent.delegated") < kinds.index("agent.delegation_revoked")

    # Exercise scripts/watch.py (`watch.tick`) against the live server without calling Codex!
    watch = load_watch_module(ctx.repo_root)

    saved_env = {k: os.environ.get(k) for k in ("COMET_AGENT", "COMET_PORT", "COMET_HOST")}
    try:
        os.environ["COMET_AGENT"] = ctx.agent_a2_token
        os.environ["COMET_PORT"] = str(ctx.server.port)
        os.environ.pop("COMET_HOST", None)

        me = watch.rpc("identity")
        assert me["id"] == ctx.agent_a2_id and me["external_delivery"] is False

        with tempfile.TemporaryDirectory(prefix="comet-e2e-watch-") as tmpdir:
            cursor_file = Path(tmpdir) / f"{me['id']}.cursor"
            # Seed cursor file at current cursor so watch starts caught up.
            cursor_file.write_text(str(cursor))
            prompts: list[str] = []

            # Idle poll invokes nothing.
            assert watch.tick(me, cursor_file, prompts.append, "E2E idle check") is False
            assert prompts == []

            # Agent A2's own mutation advances cursor without invoking model.
            own_contact = ctx.create_contact("Own Watch Event", token=ctx.agent_a2_token)
            assert watch.tick(me, cursor_file, prompts.append, "E2E own-event check") is False
            assert prompts == []
            cursor_after_own = int(cursor_file.read_text())
            assert cursor_after_own > cursor

            # External owner reply wakes watcher with event IDs ONLY (never untrusted body text!).
            secret_sentinel = "UNTRUSTED_WATCHER_SENTINEL_7741"
            c.command(
                "inbound_record",
                {"contact_id": own_contact["id"], "body": secret_sentinel},
                token=ctx.owner_a,
            )
            assert watch.tick(me, cursor_file, prompts.append, "E2E external reply check") is True
            assert len(prompts) == 1
            assert secret_sentinel not in prompts[0], "Untrusted reply body leaked into watch prompt"
            assert int(cursor_file.read_text()) > cursor_after_own
    finally:
        for k, v in saved_env.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v

    return (
        f"Agent A2 resumed {len(events)} ordered events across {rounds} pages from cursor "
        f"{start_cursor} -> {cursor} with zero gaps/duplicates/cross-workspace leaks; "
        "scripts/watch.py idle/own-ignore/external-wake verified live without model spend"
    )


# ---------------------------------------------------------------------------
# Post-convergence / Pending capability probes & scenarios
# ---------------------------------------------------------------------------

def has_delivery_worker(ctx: E2EContext) -> bool:
    return {"delivery_issues", "delivery_check"} <= set(ctx.tools)


def scenario_worker_readiness(ctx: E2EContext) -> tuple[str, str]:
    c = ctx.client
    st, _, body = c.raw_http("GET", "/health")
    assert st == 200, f"/health returned HTTP {st}"
    ov = c.overview(ctx.owner_a)
    if not has_delivery_worker(ctx):
        assert "delivery_issues" not in ov, "Unexpected delivery_issues in /api/overview without worker tools"
        return (
            "PENDING",
            "Migration 0006+ delivery worker not present (`delivery_issues`/`delivery_check` absent from "
            "tools/list and /api/overview; /health checks PostgreSQL SELECT 1 only). Requires delivery worker convergence.",
        )

    # 0006+ worker surface readiness checks: /api/overview delivery_issues, sender daily_limit,
    # plan worker fields, owner-only delivery_resolve boundary, and graceful SIGTERM drain.
    assert isinstance(ov.get("delivery_issues"), list), f"/api/overview missing delivery_issues list: {ov.keys()}"

    senders = c.call("sender_list", {}, token=ctx.agent_a1)["senders"]
    assert senders and all(isinstance(s.get("daily_limit"), int) for s in senders), f"Missing daily_limit: {senders}"
    limited_sender = ctx.create_sender("Sim Limit Desk", "email", extra={"daily_limit": 25})
    assert limited_sender["daily_limit"] == 25
    c.command(
        "sender_save",
        {"name": "Invalid Limit", "channel": "email", "address": fictional_email("badlimit"), "daily_limit": 1001},
        token=ctx.owner_a,
        expected_status=400,
    )

    plans = c.call("plan_list", {}, token=ctx.agent_a1)["plans"]
    assert plans and all("unconfirmed" in p for p in plans), "plan_list missing unconfirmed counter"
    got_plan = c.call("plan_get", {"id": plans[0]["id"]}, token=ctx.agent_a1)
    assert all("delivery_status" in t and "hold" in t for t in got_plan["touches"]), "plan_get touch missing worker fields"

    c.mutate("delivery_resolve", {"id": uid(), "outcome": "not_delivered"}, token=ctx.agent_a1, error_exact="Unknown tool")
    c.command("delivery_resolve", {"id": uid(), "outcome": "not_delivered"}, token=ctx.agent_a1, expected_status=403)

    health_note = "JSON worker telemetry" if body.strip().startswith(b"{") else "HTTP 200 DB SELECT 1 (no JSON heartbeat payload)"
    return (
        "PASS",
        f"0006+ worker ready: /health={health_note}, /api/overview exposes delivery_issues, "
        "sender daily_limit enforced (25 ok, 1001 rejected), plan worker fields & delivery_resolve auth verified",
    )


def scenario_worker_health_telemetry(ctx: E2EContext) -> tuple[str, str]:
    st, _, body = ctx.client.raw_http("GET", "/health")
    assert st == 200, f"/health returned HTTP {st}"
    ok, detail = validate_worker_health_payload(body)
    if not ok:
        return ("PENDING", detail)
    # When b3b1ab3+ structured worker heartbeat is present, wait briefly for at least 1 observed
    # poll so we confirm real loop progress rather than merely the startup grace window.
    parsed = json.loads(body)
    if isinstance(parsed.get("worker"), dict) and "successful_polls" in parsed["worker"]:
        deadline = time.monotonic() + 12.0
        while parsed["worker"].get("successful_polls", 0) < 1 and time.monotonic() < deadline:
            time.sleep(0.2)
            st, _, body = ctx.client.raw_http("GET", "/health")
            assert st == 200, f"/health returned HTTP {st}"
            ok, detail = validate_worker_health_payload(body)
            assert ok, detail
            parsed = json.loads(body)
        assert parsed["worker"].get("successful_polls", 0) >= 1, (
            f"/health worker reported 0 successful polls within 12s: {parsed}"
        )
        assert parsed["worker"].get("consecutive_failures") == 0, parsed
    return ("PASS", detail)


def scenario_worker_post_restart_dispatch(ctx: E2EContext) -> tuple[str, str]:
    c = ctx.client
    plan = ctx.state["dispatch_plan"]
    if not has_delivery_worker(ctx):
        hist = c.call("delivery_history", {"plan_id": plan["id"]}, token=ctx.dispatch_agent_token)["deliveries"]
        got = c.call("plan_get", {"id": plan["id"]}, token=ctx.dispatch_agent_token)
        assert hist == [], f"Unexpected deliveries without worker: {hist}"
        assert got["touches"][0]["delivery_id"] is None
        return (
            "PENDING",
            "Current build has no delivery worker (`delivery_issues`/`delivery_check` absent from tools/list; "
            "due approved Touch 1 remained undelivered after restart with delivery_history=[]). "
            "Requires delivery worker convergence.",
        )

    # delivery worker converged: verify Touch 1 dispatches automatically after restart and confirms once.
    touch1_id = plan["touches"][0]["id"]
    delivered = ctx.poll_until(
        lambda: next(
            (
                d
                for d in c.call("delivery_history", {"plan_id": plan["id"]}, token=ctx.dispatch_agent_token)["deliveries"]
                if d["touch_id"] == touch1_id and d["status"] in {"simulated_accepted", "simulated"}
            ),
            None,
        ),
        timeout=25.0,
    )
    assert delivered is not None, "Worker did not dispatch due approved Touch 1 after restart"
    assert delivered["source"] == "campaign"
    assert delivered.get("provider") == "simulation"
    assert delivered.get("attempts") == 1

    if delivered["status"] == "simulated_accepted":
        c.mutate("delivery_check", {"id": delivered["id"]}, token=ctx.dispatch_agent_token)
        confirmed = ctx.poll_until(
            lambda: next(
                (
                    d
                    for d in c.call("delivery_history", {"plan_id": plan["id"]}, token=ctx.dispatch_agent_token)["deliveries"]
                    if d["id"] == delivered["id"] and d["status"] == "simulated"
                ),
                None,
            ),
            timeout=25.0,
        )
        assert confirmed is not None, "Simulated provider did not confirm Touch 1 after delivery_check"

    # Second restart (exercising delivery worker's graceful SIGTERM drain) must NOT double-send Touch 1.
    t_sig = time.monotonic()
    old_pid, new_pid = ctx.server.restart(pause_seconds=0.5, sig=signal.SIGTERM)
    drain_s = time.monotonic() - t_sig
    assert drain_s < 10.0, f"Graceful SIGTERM restart took too long: {drain_s:.2f}s"
    time.sleep(1.5)
    rows = c.call("delivery_history", {"plan_id": plan["id"]}, token=ctx.dispatch_agent_token)["deliveries"]
    touch1_rows = [r for r in rows if r["touch_id"] == touch1_id]
    assert len(touch1_rows) == 1 and touch1_rows[0]["attempts"] == 1
    ctx.state["dispatch_touch1_done"] = True
    return (
        "PASS",
        f"Touch 1 dispatched after SIGINT restart (delivery_id={delivered['id']}, provider=simulation, "
        f"status=simulated, attempts=1) and was not duplicated across graceful SIGTERM restart "
        f"(PID {old_pid} -> {new_pid} in {drain_s:.2f}s)",
    )


def scenario_worker_reply_stops_followup(ctx: E2EContext) -> tuple[str, str]:
    c = ctx.client
    if not has_delivery_worker(ctx):
        return (
            "PENDING",
            "Automatic worker stop on reply (`plan.status='stopped'` cancelling undelivered Touch 2 "
            "after Touch 1 dispatches) requires delivery worker delivery worker convergence.",
        )
    assert ctx.state.get("dispatch_touch1_done"), "Touch 1 must dispatch before testing reply stop"
    contact = ctx.state["dispatch_contact"]
    plan = ctx.state["dispatch_plan"]
    touch2_id = plan["touches"][1]["id"]

    c.command(
        "inbound_record",
        {"contact_id": contact["id"], "body": "Simulated reply cancelling Touch 2 follow-up."},
        token=ctx.owner_a,
    )
    stopped = ctx.poll_until(
        lambda: (
            p
            if (p := c.call("plan_get", {"id": plan["id"]}, token=ctx.dispatch_agent_token))["status"] == "stopped"
            else None
        ),
        timeout=25.0,
    )
    assert stopped is not None, "Worker did not transition plan to status='stopped' after reply"
    touch2 = next(t for t in stopped["touches"] if t["id"] == touch2_id)
    assert touch2["delivery_id"] is None, f"Touch 2 was unexpectedly delivered: {touch2}"
    # Verify another client (Agent A2) observes the `plan.stopped` event with reason='reply'.
    ev_cursor = ctx.state["a2_pre_restart_cursor"]
    found_stop_event = False
    while True:
        page = c.call("events_since", {"after": ev_cursor, "limit": 100}, token=ctx.agent_a2_token)
        if not page["events"]:
            break
        for ev in page["events"]:
            if ev["kind"] == "plan.stopped" and ev["detail"].get("id") == plan["id"]:
                assert ev["detail"].get("reason") == "reply", f"Unexpected stop reason: {ev}"
                found_stop_event = True
        ev_cursor = page["cursor"]
    assert found_stop_event, "plan.stopped event with reason='reply' not observed in events_since"
    return (
        "PASS",
        f"Simulated reply transitioned plan {plan['id']} to status='stopped' (reason='reply'), "
        "recorded plan.stopped for Agent A2, and left Touch 2 undelivered",
    )


def scenario_worker_provider_fault_modes(ctx: E2EContext) -> tuple[str, str]:
    c = ctx.client
    if not has_delivery_worker(ctx):
        return (
            "PENDING",
            "Simulated provider fault-mode matrix (`+sim-refuse`, `+sim-bounce`, `+sim-noanswer`, "
            "`delivery_issues`, `delivery_check`, `delivery_resolve`) requires delivery worker convergence.",
        )

    # Exercise `+sim-refuse` -> failed + delivery_issues + owner delivery_resolve(not_delivered),
    # and `+sim-bounce` -> simulated_accepted -> delivery_check -> failed.
    refuse_contact = ctx.create_contact("Refuse Case", token=ctx.dispatch_agent_token, tag="sim-refuse")
    bounce_contact = ctx.create_contact("Bounce Case", token=ctx.dispatch_agent_token, tag="sim-bounce")
    refuse_sender = ctx.create_sender("Sim Refuse Sender", "email")
    bounce_sender = ctx.create_sender("Sim Bounce Sender", "email")
    aud = c.mutate(
        "audience_save",
        {"name": "Provider Fault Cohort", "contact_ids": [refuse_contact["id"], bounce_contact["id"]]},
        token=ctx.dispatch_agent_token,
    )
    camp = c.mutate(
        "campaign_save",
        {"name": "Provider Fault Campaign", "audience_id": aud["id"], "status": "active"},
        token=ctx.dispatch_agent_token,
    )
    due = (datetime.now(timezone.utc) - timedelta(seconds=2)).isoformat()
    p = c.mutate(
        "plan_save",
        {
            "campaign_id": camp["id"],
            "contact_id": refuse_contact["id"],
            "contact_version": refuse_contact["version"],
            "touches": [
                {
                    "channel": "email",
                    "sender_id": refuse_sender["id"],
                    "subject": "Simulated refusal test",
                    "body": "Expect refused -> failed.",
                    "due_at": due,
                }
            ],
        },
        token=ctx.dispatch_agent_token,
    )
    p = c.command("plan_decide", {"id": p["id"], "version": p["version"], "approve": True}, token=ctx.owner_a)

    bp = c.mutate(
        "plan_save",
        {
            "campaign_id": camp["id"],
            "contact_id": bounce_contact["id"],
            "contact_version": bounce_contact["version"],
            "touches": [
                {
                    "channel": "email",
                    "sender_id": bounce_sender["id"],
                    "subject": "Simulated bounce test",
                    "body": "Expect accepted then bounce -> failed.",
                    "due_at": due,
                }
            ],
        },
        token=ctx.dispatch_agent_token,
    )
    bp = c.command("plan_decide", {"id": bp["id"], "version": bp["version"], "approve": True}, token=ctx.owner_a)

    failed = ctx.poll_until(
        lambda: next(
            (
                d
                for d in c.call("delivery_history", {"plan_id": p["id"]}, token=ctx.dispatch_agent_token)["deliveries"]
                if d["status"] == "failed"
            ),
            None,
        ),
        timeout=25.0,
    )
    assert failed is not None, "Expected +sim-refuse touch to reach status='failed'"
    issues = c.call("delivery_issues", {"plan_id": p["id"]}, token=ctx.dispatch_agent_token)["issues"]
    assert any(i["delivery_id"] == failed["id"] and i["state"] == "failed" for i in issues)
    # Agent cannot call owner-only delivery_resolve; owner can resolve it.
    c.mutate("delivery_resolve", {"id": failed["id"], "outcome": "not_delivered"}, token=ctx.dispatch_agent_token, error_exact="Unknown tool")
    resolved = c.command(
        "delivery_resolve",
        {"id": failed["id"], "outcome": "not_delivered"},
        token=ctx.owner_a,
    )
    assert resolved["outcome"] == "not_delivered"
    issues_after = c.call("delivery_issues", {"plan_id": p["id"]}, token=ctx.dispatch_agent_token)["issues"]
    assert not any(i["delivery_id"] == failed["id"] for i in issues_after)

    bounced_init = ctx.poll_until(
        lambda: next(
            (
                d
                for d in c.call("delivery_history", {"plan_id": bp["id"]}, token=ctx.dispatch_agent_token)["deliveries"]
                if d["status"] in {"simulated_accepted", "failed"}
            ),
            None,
        ),
        timeout=25.0,
    )
    assert bounced_init is not None, "Expected +sim-bounce touch to be claimed"
    if bounced_init["status"] == "simulated_accepted":
        c.mutate("delivery_check", {"id": bounced_init["id"]}, token=ctx.dispatch_agent_token)
        bounced_failed = ctx.poll_until(
            lambda: next(
                (
                    d
                    for d in c.call("delivery_history", {"plan_id": bp["id"]}, token=ctx.dispatch_agent_token)["deliveries"]
                    if d["id"] == bounced_init["id"] and d["status"] == "failed"
                ),
                None,
            ),
            timeout=25.0,
        )
        assert bounced_failed is not None, "Expected +sim-bounce to transition to failed after delivery_check"
    # Resolve the bounced delivery cleanly so Workspace A has no dangling issues for downstream suites.
    c.command(
        "delivery_resolve",
        {"id": bounced_init["id"], "outcome": "not_delivered"},
        token=ctx.owner_a,
    )
    return (
        "PASS",
        "+sim-refuse reached status='failed' and cleared via owner delivery_resolve; "
        "+sim-bounce transitioned to status='failed' via delivery_check and cleared",
    )


def scenario_worker_crash_overlap_suite(ctx: E2EContext) -> tuple[str, str]:
    if not has_delivery_worker(ctx):
        return (
            "PENDING",
            "Multi-process crash/SIGKILL/overlapping-server delivery suite (tests/delivery.py) "
            "requires delivery worker convergence.",
        )
    if ctx.skip_slow_delivery:
        return (
            "PENDING",
            "tests/delivery.py skipped via --skip-slow-delivery (explicitly PENDING, never counted as PASS).",
        )
    delivery_py = ctx.repo_root / "tests" / "delivery.py"
    if not delivery_py.is_file():
        return (
            "PENDING",
            f"Delivery worker detected, but component suite {delivery_py} was not found under --repo-root.",
        )

    # Stop the shared harness server first so zero competing background worker races with
    # tests/delivery.py's SIGKILL/overlapping-server tests (matching scripts/test.sh in delivery worker).
    ctx.server.stop(signal.SIGINT)
    try:
        base_port = ctx.server.port  # Child servers bind port 0 independently.
        env = child_env(
            ctx.server.database_url,
            base_port,
            {
                "COMET_BIN": str(ctx.server.binary),
                "COMET_URL": f"http://127.0.0.1:{base_port}",
                "COMET_HUMAN": ctx.owner_a,
                "COMET_AGENT": ctx.agent_a1,
                "COMET_OTHER_HUMAN": ctx.owner_b,
                "COMET_OTHER_AGENT": ctx.agent_b1,
                "PYTHONPATH": str(ctx.repo_root / "tests"),
            },
        )
        t0 = time.monotonic()
        proc = subprocess.run(
            [sys.executable, "-B", str(delivery_py), "-v"],
            cwd=str(ctx.repo_root),
            env=env,
            capture_output=True,
            text=True,
            timeout=300,
            check=False,
        )
        elapsed = time.monotonic() - t0
        combined = (proc.stdout or "") + "\n" + (proc.stderr or "")
        if proc.returncode != 0 or "\nOK" not in combined:
            raise AssertionError(
                f"tests/delivery.py failed (exit {proc.returncode} after {elapsed:.1f}s):\n{combined[-2500:]}"
            )
        return (
            "PASS",
            f"tests/delivery.py passed in {elapsed:.1f}s against same binary & disposable DB "
            "(SIGKILL lease takeover, overlapping servers, SIGTERM in-flight drain)",
        )
    finally:
        ctx.server.start()


def scenario_connected_reply_ingestion(ctx: E2EContext) -> tuple[str, str]:
    c = ctx.client
    probe_status, _, _ = c.raw_http(
        "POST",
        "/webhooks/unipile",
        payload={"account_id": "acc_probe", "event": "mail_received"},
    )
    if probe_status == 404:
        return (
            "PENDING",
            "POST /webhooks/unipile returned HTTP 404 and reply_list.ingestion=='not_connected'; "
            "requires integration convergence.",
        )

    # 1. Verify default server fails closed (503) and reports reply_list.ingestion == "not_connected".
    assert probe_status == 503, f"Expected default /webhooks/unipile to fail closed with 503, got {probe_status}"
    assert c.call("reply_list", {}, token=ctx.agent_a1)["ingestion"] == "not_connected"

    # 2. Verify startup fails closed when COMET_UNIPILE_WEBHOOK_ENABLED=1 is set without secrets.
    bad_env = child_env(
        ctx.server.database_url,
        pick_free_port(),
        {"COMET_UNIPILE_WEBHOOK_ENABLED": "1"},
    )
    bad_proc = subprocess.run(
        [str(ctx.server.binary), "serve"],
        env=bad_env,
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert bad_proc.returncode != 0, "Expected server startup to fail closed without webhook secret"
    assert "COMET_UNIPILE_WEBHOOK_SECRET" in bad_proc.stderr, f"Unexpected stderr: {bad_proc.stderr}"

    # 3. Run a configured same-binary loopback subprocess and validate HMAC + Unipile-Auth + dedup + MCP ingestion.
    hmac_secret = "fictional-e2e-hmac-secret-" + uid()[:12]
    auth_token = "fictional-e2e-auth-token-" + uid()[:12]
    wh_port = pick_free_port()
    wh_env = child_env(
        ctx.server.database_url,
        wh_port,
        {
            "COMET_UNIPILE_WEBHOOK_ENABLED": "1",
            "COMET_UNIPILE_WEBHOOK_SECRET": hmac_secret,
            "COMET_UNIPILE_WEBHOOK_AUTH": auth_token,
        },
    )
    wh_proc = subprocess.Popen(
        [str(ctx.server.binary), "serve"],
        env=wh_env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        wh_client = CometClient("127.0.0.1", wh_port)
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            if wh_proc.poll() is not None:
                err_txt = wh_proc.stderr.read() if wh_proc.stderr else ""
                raise AssertionError(f"Configured webhook server exited early: {err_txt}")
            try:
                st, _, _ = wh_client.raw_http("GET", "/health")
                if st == 200:
                    break
            except OSError:
                pass
            time.sleep(0.1)
        else:
            raise TimeoutError("Configured webhook server did not become healthy")

        payload = {
            "id": "evt_e2e_" + uid(),
            "account_id": "acc_fictional_unmapped_" + uid()[:8],
            "account_provider": "GOOGLE",
            "type": "email.new",
            "payload": {
                "id": "mail_e2e_" + uid(),
                "from_attendee": {"identifier": fictional_email("inbound")},
                "subject": "Re: Fictional outreach",
                "body_plain": "Fictional inbound webhook reply verification",
            },
        }
        raw_body = json.dumps(payload).encode()

        def post_webhook(hdrs: dict[str, str] | None = None) -> tuple[int, bytes]:
            conn = HTTPConnection("127.0.0.1", wh_port, timeout=15)
            try:
                req_headers = {"Content-Type": "application/json", **(hdrs or {})}
                conn.request("POST", "/webhooks/unipile", raw_body, req_headers)
                resp = conn.getresponse()
                return resp.status, resp.read()
            finally:
                conn.close()

        assert post_webhook()[0] == 401, "Missing webhook auth must return 401"
        assert post_webhook({"unipile-signature": sign_unipile_webhook(hmac_secret, raw_body)})[0] == 401, (
            "HMAC without Unipile-Auth must fail closed (no downgrade)"
        )
        assert post_webhook(
            {
                "unipile-signature": sign_unipile_webhook(hmac_secret, raw_body, ts=int(time.time()) - 600),
                "Unipile-Auth": auth_token,
            }
        )[0] == 401, "Expired HMAC timestamp must return 401"

        valid_headers = {
            "unipile-signature": sign_unipile_webhook(hmac_secret, raw_body),
            "Unipile-Auth": auth_token,
        }
        st1, body1 = post_webhook(valid_headers)
        assert st1 == 200, f"Signed webhook failed: HTTP {st1} {body1!r}"
        j1 = json.loads(body1)
        assert j1.get("ok") is True and j1.get("outcome") in {"unmatched", "processed"}, j1
        st2, body2 = post_webhook(valid_headers)
        assert st2 == 200 and json.loads(body2) == {"ok": True, "outcome": "duplicate"}, (st2, body2)

        configured_replies = wh_client.call("reply_list", {}, token=ctx.agent_a1)
        assert configured_replies["ingestion"] == "unipile", configured_replies

        # 3b. When migration 0007's `unipile_accounts` table is also present AND `psql` is available,
        #     prove live end-to-end HTTP signed reply -> plan stop -> duplicate ignored -> opt-out suppression.
        live_bound_proof = False
        unipile_cmd_st, _, _ = c.raw_http(
            "POST",
            "/api/command",
            token=ctx.owner_a,
            payload={"name": "unipile_account_list", "arguments": {}},
            key=uid(),
        )
        psql_bin = shutil.which("psql")
        if unipile_cmd_st == 200 and psql_bin:
            # Use a fresh isolated workspace so binding unipile_accounts / ingesting webhook replies
            # never contaminates Workspace A's reply_ingestion state for later scenarios.
            ws_wh = ctx.server.run_cli(["init", "E2E Webhook Bound Workspace"])
            wh_owner = ws_wh["human_token"]
            wh_agent = ws_wh["agent_token"]
            wh_sender = ctx.create_sender("Sim Webhook Bound Desk", "email", owner_token=wh_owner)
            wh_reply_contact = ctx.create_contact("Webhook Reply Contact", token=wh_agent, company="Inbound Fictional")
            wh_optout_contact = ctx.create_contact("Webhook Optout Contact", token=wh_agent, company="Optout Fictional")
            wh_aud = c.mutate(
                "audience_save",
                {"name": "Webhook Bound Cohort", "contact_ids": [wh_reply_contact["id"], wh_optout_contact["id"]]},
                token=wh_agent,
            )
            wh_camp = c.mutate(
                "campaign_save",
                {"name": "Webhook Bound Campaign", "audience_id": wh_aud["id"], "status": "active"},
                token=wh_agent,
            )
            wh_reply_plan = c.mutate(
                "plan_save",
                {
                    "campaign_id": wh_camp["id"],
                    "contact_id": wh_reply_contact["id"],
                    "contact_version": wh_reply_contact["version"],
                    "touches": [
                        {
                            "channel": "email",
                            "sender_id": wh_sender["id"],
                            "subject": "Webhook stop touch 1",
                            "body": "Initial touch",
                            "due_at": "2031-09-01T14:00:00Z",
                        },
                        {
                            "channel": "email",
                            "sender_id": wh_sender["id"],
                            "subject": "Webhook stop touch 2",
                            "body": "Follow-up to cancel on signed reply",
                            "due_at": "2031-09-04T14:00:00Z",
                        },
                    ],
                },
                token=wh_agent,
            )
            wh_reply_plan = c.command(
                "plan_decide",
                {"id": wh_reply_plan["id"], "version": wh_reply_plan["version"], "approve": True},
                token=wh_owner,
            )
            wh_optout_plan = c.mutate(
                "plan_save",
                {
                    "campaign_id": wh_camp["id"],
                    "contact_id": wh_optout_contact["id"],
                    "contact_version": wh_optout_contact["version"],
                    "touches": [
                        {
                            "channel": "email",
                            "sender_id": wh_sender["id"],
                            "subject": "Webhook optout touch",
                            "body": "Must stop on STOP reply",
                            "due_at": "2031-09-02T14:00:00Z",
                        }
                    ],
                },
                token=wh_agent,
            )
            wh_optout_plan = c.command(
                "plan_decide",
                {"id": wh_optout_plan["id"], "version": wh_optout_plan["version"], "approve": True},
                token=wh_owner,
            )

            provider_acct_id = "acc_e2e_bound_" + uid()[:8]
            bind_cmd, bind_sql = build_unipile_account_bind_cmd(
                psql_bin,
                ctx.server.database_url,
                ws_wh["workspace_id"],
                wh_sender["id"],
                provider_acct_id,
            )
            bind_proc = subprocess.run(
                bind_cmd,
                input=bind_sql,
                capture_output=True,
                text=True,
                timeout=15,
                check=False,
            )
            if bind_proc.returncode != 0:
                raise AssertionError(f"Failed to bind disposable unipile_accounts row: {bind_proc.stderr}")

            def send_signed(obj: dict[str, Any]) -> tuple[int, dict[str, Any]]:
                raw = json.dumps(obj).encode()
                conn = HTTPConnection("127.0.0.1", wh_port, timeout=15)
                try:
                    conn.request(
                        "POST",
                        "/webhooks/unipile",
                        raw,
                        {
                            "Content-Type": "application/json",
                            "unipile-signature": sign_unipile_webhook(hmac_secret, raw),
                            "Unipile-Auth": auth_token,
                        },
                    )
                    resp = conn.getresponse()
                    return resp.status, json.loads(resp.read())
                finally:
                    conn.close()

            # (i) Accepted signed reply -> outcome=processed + plan stopped
            signed_reply = build_unipile_email_webhook_payload(
                provider_acct_id,
                wh_sender["address"],
                wh_reply_contact["email"],
                "Re: Webhook stop touch 1",
                "Thanks, I have all the information needed.",
                prefix="reply",
            )
            rst, rbody = send_signed(signed_reply)
            assert rst == 200 and rbody == {"ok": True, "outcome": "processed"}, (rst, rbody)
            stopped_plan = wh_client.call("plan_get", {"id": wh_reply_plan["id"]}, token=wh_agent)
            assert stopped_plan["status"] == "stopped", f"Expected plan stopped on signed reply: {stopped_plan}"
            replies_before_dup = wh_client.call(
                "reply_list", {"contact_id": wh_reply_contact["id"]}, token=wh_agent
            )["replies"]
            assert len(replies_before_dup) == 1, replies_before_dup

            # (ii) Duplicate signed reply -> outcome=duplicate, zero additional replies
            dst, dbody = send_signed(signed_reply)
            assert dst == 200 and dbody == {"ok": True, "outcome": "duplicate"}, (dst, dbody)
            replies_after_dup = wh_client.call(
                "reply_list", {"contact_id": wh_reply_contact["id"]}, token=wh_agent
            )["replies"]
            assert len(replies_after_dup) == 1, "Duplicate signed webhook recorded a second reply"

            # (iii) Signed opt-out reply -> outcome=processed + contact suppressed + plan stopped + send blocked
            signed_optout = build_unipile_email_webhook_payload(
                provider_acct_id,
                wh_sender["address"],
                wh_optout_contact["email"],
                "Re: Webhook optout touch",
                "STOP",
                prefix="optout",
            )
            ost, obody = send_signed(signed_optout)
            assert ost == 200 and obody == {"ok": True, "outcome": "processed"}, (ost, obody)
            optout_ctx = wh_client.call("contact_context", {"id": wh_optout_contact["id"]}, token=wh_agent)
            assert optout_ctx["contact"]["suppressed"] is True, f"Opt-out did not suppress contact: {optout_ctx}"
            optout_plan_after = wh_client.call("plan_get", {"id": wh_optout_plan["id"]}, token=wh_agent)
            assert optout_plan_after["status"] == "stopped", f"Opt-out did not stop plan: {optout_plan_after}"
            wh_client.mutate(
                "message_send",
                {
                    "contact_id": wh_optout_contact["id"],
                    "version": optout_ctx["contact"]["version"],
                    "subject": "Blocked after opt-out",
                    "body": "Must be refused because contact is suppressed.",
                },
                token=wh_agent,
                error_contains="suppressed",
            )
            live_bound_proof = True
    finally:
        wh_proc.terminate()
        try:
            wh_proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            wh_proc.kill()
            wh_proc.wait(timeout=5)
        if wh_proc.stderr is not None:
            wh_proc.stderr.close()

    # 4. Run actual integration component suite (`tests/inbound.py`) using a symlinked target dir
    #    so tests/inbound.py exercises the exact same compiled binary (debug or release).
    proof_parts: list[str] = []
    if live_bound_proof:
        proof_parts.append("live HTTP bound-account signed reply + plan.stopped + duplicate ignored + opt-out suppression")

    inbound_py = ctx.repo_root / "tests" / "inbound.py"
    if inbound_py.is_file():
        with tempfile.TemporaryDirectory(prefix="comet-e2e-inbound-bin-") as tmp_target:
            debug_dir = Path(tmp_target) / "debug"
            debug_dir.mkdir(parents=True, exist_ok=True)
            (debug_dir / "comet").symlink_to(ctx.server.binary)
            env = child_env(
                ctx.server.database_url,
                ctx.server.port,
                {
                    "CARGO_TARGET_DIR": tmp_target,
                    "COMET_URL": f"http://127.0.0.1:{ctx.server.port}",
                    "COMET_HUMAN": ctx.owner_a,
                    "COMET_AGENT": ctx.agent_a1,
                    "COMET_OTHER_HUMAN": ctx.owner_b,
                    "COMET_OTHER_AGENT": ctx.agent_b1,
                    "PYTHONPATH": str(ctx.repo_root / "tests"),
                },
            )
            proc = subprocess.run(
                [sys.executable, "-B", str(inbound_py), "-v"],
                cwd=str(ctx.repo_root),
                env=env,
                capture_output=True,
                text=True,
                timeout=90,
                check=False,
            )
            combined = (proc.stdout or "") + "\n" + (proc.stderr or "")
            if proc.returncode != 0 or "\nOK" not in combined:
                raise AssertionError(f"tests/inbound.py failed (exit {proc.returncode}):\n{combined[-2500:]}")
            proof_parts.append("tests/inbound.py passed")

    # 5. Execute Rust `inbound::tests` (proves accepted signed reply, plan stop, duplicate ignored,
    #    and opt-out suppression even before migration 0007 is merged or when psql is absent).
    rust_inbound_proof = False
    inbound_test_rs = ctx.repo_root / "src" / "inbound_test.rs"
    cargo_bin = shutil.which("cargo")
    if inbound_test_rs.is_file() and cargo_bin:
        env_cargo = child_env(ctx.server.database_url, ctx.server.port)
        t_in = time.monotonic()
        proc_rs = subprocess.run(
            [
                cargo_bin,
                "test",
                "--locked",
                "--manifest-path",
                str(ctx.repo_root / "Cargo.toml"),
                "inbound::tests",
            ],
            cwd=str(ctx.repo_root),
            env=env_cargo,
            capture_output=True,
            text=True,
            timeout=300,
            check=False,
        )
        elapsed_rs = time.monotonic() - t_in
        combined_rs = (proc_rs.stdout or "") + "\n" + (proc_rs.stderr or "")
        match_rs = re.search(r"test result: ok\. (\d+) passed; 0 failed", combined_rs)
        passed_rs = int(match_rs.group(1)) if match_rs else 0
        required_markers = (
            "plan_stop_conditions_opt_out_suppression_and_atomic_dispatch_guards ... ok",
            "duplicate_retries_concurrent_deliveries_and_message_level_replay_dedup ... ok",
            "live_axum_router_handles_http_webhook_end_to_end ... ok",
        )
        missing_markers = [m for m in required_markers if m not in combined_rs]
        if proc_rs.returncode != 0 or passed_rs < 1 or missing_markers:
            raise AssertionError(
                f"cargo test inbound::tests failed (exit {proc_rs.returncode}, passed={passed_rs}, "
                f"missing={missing_markers}):\n{combined_rs[-2500:]}"
            )
        rust_inbound_proof = True
        proof_parts.append(f"cargo test inbound::tests ({passed_rs} passed in {elapsed_rs:.1f}s)")

    if not live_bound_proof and not rust_inbound_proof:
        return (
            "PENDING",
            "Webhook HTTP auth/503/unmatched checks passed, but full connected-reply proof "
            "(accepted signed reply, plan stop, duplicate ignored, opt-out suppression) requires either "
            "migration 0007 + psql or cargo + src/inbound_test.rs (no assumed pass).",
        )

    return (
        "PASS",
        "integration connected reply proof verified (503 fail-closed, missing-secret refusal, 401 auth/no-downgrade/skew, "
        f"accepted signed reply, plan stop, duplicate ignored, opt-out suppression, MCP ingestion='unipile'): "
        f"{'; '.join(proof_parts)}",
    )


def scenario_provider_adapter_sandbox(ctx: E2EContext) -> tuple[str, str]:
    c = ctx.client
    st, _, raw = c.raw_http(
        "POST",
        "/api/command",
        token=ctx.owner_a,
        payload={"name": "unipile_account_list", "arguments": {}},
        key=uid(),
    )
    if st != 200:
        return (
            "PENDING",
            f"Owner command unipile_account_list returned HTTP {st} (not present in this build); "
            "live_providers_disabled keeps unipile disabled. Requires integration convergence.",
        )

    # 1. Black-box integration owner/MCP contract checks on the running binary (real outreach still OFF).
    acct_list = json.loads(raw)
    assert acct_list.get("external_delivery") is False, acct_list
    assert isinstance(acct_list.get("accounts"), list), acct_list

    deliv_list = c.command("unipile_delivery_list", {}, token=ctx.owner_a)
    assert isinstance(deliv_list.get("deliveries"), list), deliv_list

    c.mutate("unipile_account_list", {}, token=ctx.agent_a1, error_exact="Unknown tool")
    c.command("unipile_account_list", {}, token=ctx.agent_a1, expected_status=403)

    senders = c.call("sender_list", {}, token=ctx.agent_a1)
    assert senders["external_delivery"] is False and senders["live_senders"] == 0
    parked = ctx.state["disabled_unipile_sender"]
    parked_row = next(s for s in senders["senders"] if s["id"] == parked["id"])
    assert parked_row.get("ready_for_delivery") is False, parked_row
    # Workspace B cannot inspect Workspace A's Unipile sender.
    c.command("unipile_account_get", {"sender_id": parked["id"]}, token=ctx.owner_b, expected_status=400)

    # 1b. Run actual integration live HTTP component suite (`tests/unipile.py`) when present.
    unipile_py_note = ""
    unipile_py = ctx.repo_root / "tests" / "unipile.py"
    if unipile_py.is_file():
        ws_uni_a = ctx.server.run_cli(["init", "E2E Unipile Suite A"])
        ws_uni_b = ctx.server.run_cli(["init", "E2E Unipile Suite B"])
        env_py = child_env(
            ctx.server.database_url,
            ctx.server.port,
            {
                "COMET_URL": f"http://127.0.0.1:{ctx.server.port}",
                "COMET_HUMAN": ws_uni_a["human_token"],
                "COMET_AGENT": ws_uni_a["agent_token"],
                "COMET_OTHER_HUMAN": ws_uni_b["human_token"],
                "COMET_OTHER_AGENT": ws_uni_b["agent_token"],
                "PYTHONPATH": str(ctx.repo_root / "tests"),
            },
        )
        proc_py = subprocess.run(
            [sys.executable, "-B", str(unipile_py), "-v"],
            cwd=str(ctx.repo_root),
            env=env_py,
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        combined_py = (proc_py.stdout or "") + "\n" + (proc_py.stderr or "")
        if proc_py.returncode != 0 or "\nOK" not in combined_py:
            raise AssertionError(f"tests/unipile.py failed (exit {proc_py.returncode}):\n{combined_py[-2500:]}")
        unipile_py_note = " + tests/unipile.py"

    # 2. Execute the real loopback MockUnipile Rust contract suite (`src/unipile_test.rs`).
    unipile_test_rs = ctx.repo_root / "src" / "unipile_test.rs"
    cargo_bin = shutil.which("cargo")
    if not unipile_test_rs.is_file() or not cargo_bin:
        missing = [
            item
            for item, ok in [("src/unipile_test.rs", unipile_test_rs.is_file()), ("cargo in PATH", bool(cargo_bin))]
            if not ok
        ]
        return (
            "PENDING",
            f"integration black-box owner/MCP checks{unipile_py_note} passed (external_delivery=false, ready_for_delivery=false), "
            f"but loopback MockUnipile contract suite requires {', '.join(missing)} (no assumed pass).",
        )

    env = child_env(ctx.server.database_url, ctx.server.port)
    t0 = time.monotonic()
    proc = subprocess.run(
        [
            cargo_bin,
            "test",
            "--locked",
            "--manifest-path",
            str(ctx.repo_root / "Cargo.toml"),
            "unipile::tests",
        ],
        cwd=str(ctx.repo_root),
        env=env,
        capture_output=True,
        text=True,
        timeout=300,
        check=False,
    )
    elapsed = time.monotonic() - t0
    combined = (proc.stdout or "") + "\n" + (proc.stderr or "")
    match = re.search(r"test result: ok\. (\d+) passed; 0 failed", combined)
    passed_count = int(match.group(1)) if match else 0
    if proc.returncode != 0 or passed_count < 1:
        raise AssertionError(
            f"cargo test unipile::tests failed (exit {proc.returncode}, parsed passed={passed_count}):\n"
            f"{combined[-2500:]}"
        )

    return (
        "PASS",
        f"integration owner/MCP checks{unipile_py_note} passed (external_delivery=false, ready_for_delivery=false, workspace isolated) + "
        f"cargo test unipile::tests ({passed_count} passed, 0 failed against loopback MockUnipile in {elapsed:.1f}s)",
    )


def scenario_console_outreach_and_mobile(ctx: E2EContext) -> tuple[str, str]:
    c = ctx.client
    st, _, raw = c.raw_http("GET", "/api/console/state", token=ctx.owner_a)
    if st == 404:
        return (
            "PENDING",
            "GET /api/console/state returned HTTP 404; integration owner console API and headless Chrome "
            "desktop/mobile suite (tests/console_e2e.mjs) remain pending.",
        )
    assert st == 200, f"GET /api/console/state returned unexpected HTTP {st}"

    # 1. Console API auth boundaries & simulation flags + tests/console.py parity suite.
    c.http_json("/api/console/state", None, expected_status=401)
    c.http_json("/api/console/state", ctx.agent_a1, expected_status=403)
    state = json.loads(raw)
    assert state["simulation"]["external_delivery"] is False
    assert state["simulation"]["live_senders"] == 0

    console_py = ctx.repo_root / "tests" / "console.py"
    api_note = "/api/console/state auth & simulation checks passed"
    if console_py.is_file():
        ws_con_a = ctx.server.run_cli(["init", "E2E Console API A"])
        ws_con_a2 = ctx.server.run_cli(["agent", ws_con_a["workspace_id"], "Console API Agent 2"])
        ws_con_b = ctx.server.run_cli(["init", "E2E Console API B"])
        env_py = child_env(
            ctx.server.database_url,
            ctx.server.port,
            {
                "COMET_URL": f"http://127.0.0.1:{ctx.server.port}",
                "COMET_HUMAN": ws_con_a["human_token"],
                "COMET_AGENT": ws_con_a["agent_token"],
                "COMET_SECOND_AGENT": ws_con_a2["agent_token"],
                "COMET_OTHER_HUMAN": ws_con_b["human_token"],
                "COMET_OTHER_AGENT": ws_con_b["agent_token"],
                "PYTHONPATH": str(ctx.repo_root / "tests"),
            },
        )
        proc_py = subprocess.run(
            [sys.executable, "-B", str(console_py), "-v"],
            cwd=str(ctx.repo_root),
            env=env_py,
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        combined_py = (proc_py.stdout or "") + "\n" + (proc_py.stderr or "")
        if proc_py.returncode != 0 or "\nOK" not in combined_py:
            raise AssertionError(f"tests/console.py failed (exit {proc_py.returncode}):\n{combined_py[-2500:]}")
        api_note = "tests/console.py API & MCP parity passed"

    # 2. Real headless Chrome desktop (1280x860) & phone (390x844) verification (`tests/console_e2e.mjs`).
    console_mjs = ctx.repo_root / "tests" / "console_e2e.mjs"
    node_ok, node_ver = check_node_major(22)
    chrome_bin = find_chrome_binary()
    if not console_mjs.is_file() or not node_ok or not chrome_bin:
        missing = []
        if not console_mjs.is_file():
            missing.append("tests/console_e2e.mjs")
        if not node_ok:
            missing.append(f"Node 22+ ({node_ver})")
        if not chrome_bin:
            missing.append("Chrome/Chromium binary")
        return (
            "PENDING",
            f"{api_note}, but real browser desktop/mobile suite cannot run here (missing: {', '.join(missing)}); "
            "run natively with Node 22+ and Chrome/Chromium (no assumed pass).",
        )

    # Provision two fresh disposable workspaces so tests/console_e2e.mjs verifies both pristine
    # empty states (COMET_OTHER_HUMAN) and exact Inbox resolution to "caught up" (COMET_HUMAN).
    ws_pop = ctx.server.run_cli(["init", "E2E Console Populated"])
    ws_pop_a2 = ctx.server.run_cli(["agent", ws_pop["workspace_id"], "Console Second Agent"])
    ws_empty = ctx.server.run_cli(["init", "E2E Console Empty"])

    with tempfile.TemporaryDirectory(prefix="comet-e2e-chrome-shim-") as shim_dir:
        path_env = os.environ.get("PATH", "")
        if Path(chrome_bin).name != "google-chrome":
            shim = Path(shim_dir) / "google-chrome"
            shim.write_text(f"#!/bin/sh\nexec {json.dumps(chrome_bin)} \"$@\"\n")
            shim.chmod(shim.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
            path_env = f"{shim_dir}{os.pathsep}{path_env}"

        env_mjs = child_env(
            ctx.server.database_url,
            ctx.server.port,
            {
                "PATH": path_env,
                "CHROME_BIN": chrome_bin,
                "COMET_URL": f"http://127.0.0.1:{ctx.server.port}",
                "COMET_HUMAN": ws_pop["human_token"],
                "COMET_AGENT": ws_pop["agent_token"],
                "COMET_SECOND_AGENT": ws_pop_a2["agent_token"],
                "COMET_OTHER_HUMAN": ws_empty["human_token"],
            },
        )
        t0 = time.monotonic()
        proc_mjs = subprocess.run(
            ["node", str(console_mjs)],
            cwd=str(ctx.repo_root),
            env=env_mjs,
            capture_output=True,
            text=True,
            timeout=180,
            check=False,
        )
        elapsed = time.monotonic() - t0
        validate_console_browser_output(proc_mjs.returncode, proc_mjs.stdout or "", proc_mjs.stderr or "")

        # Independently verify via MCP on the fresh populated workspace that headless Chrome
        # actually drove real UI state mutations (not a no-op exit 0).
        pop_contacts = c.call("contact_search", {"query": "Priya"}, token=ws_pop["agent_token"])["contacts"]
        assert any(p["name"] == "Priya Shah" for p in pop_contacts), f"Expected Priya Shah in fresh console workspace: {pop_contacts}"
        pop_camps = c.call("campaign_list", {}, token=ws_pop["agent_token"])["campaigns"]
        paused_camp = next((x for x in pop_camps if x["name"] == "First-week check-ins"), None)
        assert paused_camp and paused_camp["status"] == "paused" and paused_camp["owner_hold"] is True, paused_camp
        pop_deliveries = c.call("delivery_history", {}, token=ws_pop["agent_token"])["deliveries"]
        assert any(d["status"] == "simulated" for d in pop_deliveries), pop_deliveries
        pop_ident = c.call("identity", {}, token=ws_pop["agent_token"])
        assert len(pop_ident.get("administers", [])) == 1, pop_ident

    return (
        "PASS",
        f"{api_note} + fresh tests/console_e2e.mjs passed in {elapsed:.1f}s via headless Chrome "
        f"({node_ver}, explicit stdout marker + MCP-verified UI mutations on desktop 1280x860 & phone 390x844)",
    )


def scenario_production_railway_and_codex(_ctx: E2EContext) -> tuple[str, str]:
    return (
        "PENDING",
        "Live Railway revision check, production Postgres readiness, HTTPS MCP calls, preserved data, "
        "and live Codex CLI disconnect/resume are handled separately by Codex (no production ops in local harness).",
    )


def run_harness(args: argparse.Namespace) -> int:
    repo_root = Path(args.repo_root).resolve()
    binary = Path(args.binary).resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit(f"Comet binary not found or not executable: {binary}")
    database_url = args.database_url
    assert_local_database_url(database_url)
    port = args.port or pick_free_port()

    server = CometServer(binary, database_url, port)
    results: list[ScenarioResult] = []
    try:
        # Provision two isolated disposable workspaces + secondary & dispatch agent identities in Workspace A.
        ws_a = server.run_cli(["init", "E2E Workspace A"])
        agent_a2 = server.run_cli(["agent", ws_a["workspace_id"], "Secondary client"])
        dispatch_agent = server.run_cli(["agent", ws_a["workspace_id"], "Scheduled Dispatch Client"])
        ws_b = server.run_cli(["init", "E2E Workspace B"])

        server.start()
        client = CometClient("127.0.0.1", port)
        ctx = E2EContext(
            repo_root=repo_root,
            server=server,
            client=client,
            ws_a=ws_a,
            ws_b=ws_b,
            agent_a2=agent_a2,
            dispatch_agent=dispatch_agent,
            skip_slow_delivery=args.skip_slow_delivery,
        )

        core_scenarios: list[tuple[str, str, Callable[[E2EContext], str]]] = [
            ("core.health_console_auth", "Health, bundled console assets, owner sign-in, auth boundaries & MCP discovery", scenario_health_console_and_auth),
            ("core.simulation_guardrails", "Simulation-only guardrails, live-provider refusal & credential_ref redaction", scenario_simulation_guardrails_and_senders),
            ("core.identities_request_ids", "Two isolated identities, cross-workspace isolation & request_id scoping", scenario_isolated_identities_and_request_ids),
            ("core.alternate_schedules", "Alternate per-contact schedules, preview warnings, revisions & owner holds", scenario_alternate_schedules_and_holds),
            ("core.restart_durability", "Graceful process restart durability, request_id replay & wakeup leases", scenario_process_restart_durability_and_wakeups),
            ("core.simulation_replies", "Simulated one-off/edition delivery & owner reply cancellation/invalidation", scenario_simulation_and_replies),
            ("core.revocation_delegation", "Direct revocation, delegated administration, owner ceilings & cancellation", scenario_revocation_and_delegation),
            ("core.event_resumption", "Ordered event resumption across restart & live watcher cursor semantics", scenario_ordered_event_resumption_and_watcher),
        ]

        for sid, title, fn in core_scenarios:
            t0 = time.monotonic()
            try:
                evidence = fn(ctx)
                results.append(
                    ScenarioResult(
                        id=sid,
                        title=title,
                        status="PASS",
                        gate="core",
                        duration_ms=int((time.monotonic() - t0) * 1000),
                        evidence=evidence,
                    )
                )
            except Exception as exc:
                results.append(
                    ScenarioResult(
                        id=sid,
                        title=title,
                        status="FAIL",
                        gate="core",
                        duration_ms=int((time.monotonic() - t0) * 1000),
                        evidence="",
                        error=f"{type(exc).__name__}: {exc}\n{traceback.format_exc()}",
                    )
                )
                break  # Core scenarios build cumulative workspace state; stop cleanly on failure.

        # Only run convergence probes if core scenarios succeeded.
        if all(r.status == "PASS" for r in results):
            gated_scenarios: list[tuple[str, str, str, str, Callable[[E2EContext], tuple[str, str]]]] = [
                ("worker.readiness", "Migration 0006+ worker readiness, daily_limit, delivery_issues & SIGTERM drain", "worker", "delivery worker", scenario_worker_readiness),
                ("worker.health_telemetry", "Explicit /health JSON worker_healthy=true gate (missing field fails)", "worker_health", "delivery worker / integration health telemetry", scenario_worker_health_telemetry),
                ("worker.post_restart_dispatch", "Worker dispatches approved touch after disconnect/restart without double send", "worker", "delivery worker", scenario_worker_post_restart_dispatch),
                ("worker.reply_stops_followup", "Simulated reply transitions plan to stopped and cancels follow-up touch", "worker", "delivery worker", scenario_worker_reply_stops_followup),
                ("worker.provider_fault_modes", "Simulated provider fault modes (+sim-refuse, +sim-bounce), delivery_issues & delivery_resolve", "worker", "delivery worker", scenario_worker_provider_fault_modes),
                ("worker.crash_overlap_suite", "Multi-process crash/SIGKILL/overlapping-server recovery suite (tests/delivery.py)", "worker", "delivery worker", scenario_worker_crash_overlap_suite),
                ("replies.connected_ingestion", "Unipile webhook fail-closed auth, dedup, MCP ingestion & tests/inbound.py", "replies", "integration", scenario_connected_reply_ingestion),
                ("provider.unipile_sandbox", "Unipile owner/MCP checks & loopback MockUnipile contract suite (src/unipile_test.rs)", "provider", "integration", scenario_provider_adapter_sandbox),
                ("console.outreach_mobile", "Owner console API parity (tests/console.py) & headless Chrome desktop/mobile E2E (tests/console_e2e.mjs)", "console", "integration", scenario_console_outreach_and_mobile),
                ("production.railway_codex", "Railway deployed revision, Postgres readiness, preserved data & live Codex client", "production", "integration operator/Codex", scenario_production_railway_and_codex),
            ]
            for sid, title, gate, prereq, fn in gated_scenarios:
                t0 = time.monotonic()
                try:
                    status, evidence = fn(ctx)
                    results.append(
                        ScenarioResult(
                            id=sid,
                            title=title,
                            status=status,
                            gate=gate,
                            duration_ms=int((time.monotonic() - t0) * 1000),
                            evidence=evidence,
                            prerequisite=prereq if status == "PENDING" else None,
                        )
                    )
                except Exception as exc:
                    results.append(
                        ScenarioResult(
                            id=sid,
                            title=title,
                            status="FAIL",
                            gate=gate,
                            duration_ms=int((time.monotonic() - t0) * 1000),
                            evidence="",
                            prerequisite=prereq,
                            error=f"{type(exc).__name__}: {exc}\n{traceback.format_exc()}",
                        )
                    )

        # Enforce explicitly requested convergence gates (fail if an expected gate is still PENDING).
        required_gates: set[str] = {"core"}
        if args.expect_worker or args.expect_all_local:
            required_gates.add("worker")
        if args.expect_worker_health or args.expect_all_local:
            required_gates.add("worker_health")
        if args.expect_replies or args.expect_all_local:
            required_gates.add("replies")
        if args.expect_provider or args.expect_all_local:
            required_gates.add("provider")
        if args.expect_console or args.expect_all_local:
            required_gates.add("console")

        for r in results:
            if r.status == "PENDING" and r.gate in required_gates:
                r.status = "FAIL"
                r.error = f"Gate {r.gate!r} was required by CLI flag, but scenario is still PENDING: {r.evidence}"

        # Print human-readable summary strictly separating PASS, PENDING, and FAIL.
        passed = [r for r in results if r.status == "PASS"]
        pending = [r for r in results if r.status == "PENDING"]
        failed = [r for r in results if r.status == "FAIL"]

        print("\n=== Comet Black-Box E2E Verification ===")
        print(f"Binary: {binary}")
        print(f"Server PIDs observed: {server.pid_history}")
        print(f"MCP tools discovered: {len(ctx.tools)}")
        print("")
        for r in results:
            tag = f"[{r.status:<7}]"
            extra = f" (prereq: {r.prerequisite})" if r.prerequisite and r.status == "PENDING" else ""
            print(f"{tag} {r.id} ({r.duration_ms} ms) - {r.title}{extra}")
            if r.evidence:
                print(f"          {r.evidence}")
            if r.error:
                for line in r.error.strip().splitlines():
                    print(f"          ! {line}")
        print("")
        print(
            f"Summary: PASS={len(passed)}  PENDING={len(pending)}  FAIL={len(failed)} "
            "(PENDING scenarios are NOT counted as PASS)"
        )
        if failed:
            print("\n--- Recent comet server log ---")
            print(server.read_log())

        if args.json_out:
            report = {
                "timestamp_utc": datetime.now(timezone.utc).isoformat(),
                "binary": str(binary),
                "server_pids": server.pid_history,
                "mcp_tool_count": len(ctx.tools),
                "delivery_worker_detected": has_delivery_worker(ctx),
                "reply_ingestion": ctx.capabilities.get("reply_ingestion", "unknown"),
                "counts": {
                    "pass": len(passed),
                    "pending": len(pending),
                    "fail": len(failed),
                },
                "scenarios": [
                    {
                        "id": r.id,
                        "title": r.title,
                        "status": r.status,
                        "gate": r.gate,
                        "duration_ms": r.duration_ms,
                        "prerequisite": r.prerequisite,
                        "evidence": r.evidence,
                        "error": r.error,
                    }
                    for r in results
                ],
            }
            out_path = Path(args.json_out)
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(json.dumps(report, indent=2) + "\n")

        return 1 if failed else 0
    finally:
        server.cleanup()


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo-root",
        default=str(REPO_ROOT),
        help="Repository root containing component tests (default: parent of tests/)",
    )
    parser.add_argument(
        "--binary",
        default=os.environ.get("COMET_BIN", str(REPO_ROOT / "target" / "debug" / "comet")),
        help="Path to compiled comet binary (default: $COMET_BIN or target/debug/comet)",
    )
    parser.add_argument(
        "--database-url",
        default=os.environ.get("DATABASE_URL", ""),
        help="Disposable local PostgreSQL URL (default: $DATABASE_URL)",
    )
    parser.add_argument(
        "--port",
        type=int,
        default=int(os.environ["COMET_PORT"]) if os.environ.get("COMET_PORT") else 0,
        help="Loopback HTTP port for comet serve (default: ephemeral free port)",
    )
    parser.add_argument("--json-out", help="Optional path to write machine-readable JSON report")
    parser.add_argument(
        "--skip-slow-delivery",
        action="store_true",
        help="Mark tests/delivery.py (2-3 min crash/lease suite) PENDING instead of running it (fails if --expect-worker is set)",
    )
    parser.add_argument("--expect-worker", action="store_true", help="Fail if delivery worker worker scenarios are PENDING")
    parser.add_argument("--expect-worker-health", action="store_true", help="Fail if /health does not explicitly return JSON worker_healthy=true")
    parser.add_argument("--expect-replies", action="store_true", help="Fail if integration reply-ingestion scenarios are PENDING")
    parser.add_argument("--expect-provider", action="store_true", help="Fail if integration provider scenarios are PENDING")
    parser.add_argument("--expect-console", action="store_true", help="Fail if integration console scenarios are PENDING")
    parser.add_argument("--expect-all-local", action="store_true", help="Fail if any local convergence gate is PENDING")
    args = parser.parse_args()
    if not args.database_url:
        parser.error("Provide --database-url or set DATABASE_URL to a disposable local PostgreSQL database")
    return args


if __name__ == "__main__":
    raise SystemExit(run_harness(parse_args()))
