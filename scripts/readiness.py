#!/usr/bin/env python3
"""Read-only Harksome production health monitor for app operators.

Probes public endpoints only. Never sends credentials, never follows redirects,
and never mutates workspace, billing, or delivery state. Exit status is 0 when
every required check passes, 1 when a check fails closed, and 2 for usage errors.
"""
from __future__ import annotations

import argparse
import json
import os
import socket
import sys
import time
from typing import Any
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

MAX_BODY_BYTES = 65_536
DEFAULT_TIMEOUT = 10.0
LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})

HEALTH_BOOL_FIELDS = (
    "database_ready",
    "simulation_only",
    "external_delivery",
    "prospect_outreach",
    "autonomous_outreach",
    "newsletters",
    "unipile_v2",
    "worker_healthy",
)
WORKER_FIELDS = (
    "status",
    "running",
    "successful_polls",
    "consecutive_failures",
    "last_poll_at",
)
OAUTH_RESOURCE_PATH = "/.well-known/oauth-protected-resource/mcp"
OAUTH_AS_PATH = "/.well-known/oauth-authorization-server"


class UsageError(ValueError):
    """Invalid operator arguments."""


class CheckResult:
    def __init__(self, name: str, ok: bool, detail: str, **extra: Any) -> None:
        self.name = name
        self.ok = ok
        self.detail = detail
        self.extra = extra

    def as_dict(self) -> dict[str, Any]:
        payload = {"name": self.name, "ok": self.ok, "detail": self.detail}
        payload.update(self.extra)
        return payload


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: ANN001
        return None


def origin_from_env() -> str:
    host = os.environ.get("COMET_HOST")
    if host is not None:
        if not _bare_hostname(host) or "." not in host:
            raise UsageError("COMET_HOST must be a bare HTTPS hostname")
        return f"https://{host}"
    port_raw = os.environ.get("COMET_PORT", "4317")
    try:
        port = int(port_raw)
    except ValueError as exc:
        raise UsageError("COMET_PORT must be an integer") from exc
    if not 1 <= port <= 65535:
        raise UsageError("COMET_PORT must be between 1 and 65535")
    return f"http://127.0.0.1:{port}"


def _bare_hostname(host: str) -> bool:
    if not host or host.startswith(".") or host.endswith(".") or ".." in host:
        return False
    return all(c.isalnum() or c in ".-" for c in host)


def parse_origin(raw: str) -> str:
    value = raw.strip()
    if not value:
        raise UsageError("Target URL is empty")
    parts = urlsplit(value)
    if parts.username or parts.password:
        raise UsageError("Target URL must not include credentials")
    if parts.query or parts.fragment:
        raise UsageError("Target URL must not include a query or fragment")
    if parts.path not in ("", "/"):
        raise UsageError("Target URL must be an origin with no path")
    if parts.scheme not in ("http", "https"):
        raise UsageError("Target URL must use http or https")
    host = parts.hostname
    if host is None:
        raise UsageError("Target URL is missing a host")
    loopback = host in LOOPBACK_HOSTS
    if parts.scheme == "http" and not loopback:
        raise UsageError("Remote targets must use HTTPS")
    if parts.scheme == "https" and not loopback and "." not in host:
        raise UsageError("Remote HTTPS host must be a dotted hostname")
    if not loopback and not _bare_hostname(host):
        raise UsageError("Host contains unsupported characters")
    if parts.port is not None and not 1 <= parts.port <= 65535:
        raise UsageError("Target port is out of range")
    netloc = host if parts.port is None else f"{host}:{parts.port}"
    if host == "::1":
        netloc = "[::1]" if parts.port is None else f"[::1]:{parts.port}"
    return f"{parts.scheme}://{netloc}"


def expect_oauth_default(origin: str) -> bool:
    return urlsplit(origin).scheme == "https"


class ProbeClient:
    def __init__(self, origin: str, timeout: float) -> None:
        self.origin = origin.rstrip("/")
        self.timeout = timeout
        self.opener = build_opener(ProxyHandler({}), NoRedirect)

    def request(
        self,
        method: str,
        path: str,
        headers: dict[str, str] | None = None,
    ) -> tuple[int, dict[str, str], bytes]:
        url = f"{self.origin}{path}"
        req = Request(url, method=method, headers=headers or {})
        try:
            with self.opener.open(req, timeout=self.timeout) as resp:
                body = resp.read(MAX_BODY_BYTES + 1)
                status = getattr(resp, "status", None) or resp.getcode()
                hdrs = {k.lower(): v for k, v in resp.headers.items()}
        except HTTPError as exc:
            body = exc.read(MAX_BODY_BYTES + 1) if exc.fp is not None else b""
            status = exc.code
            hdrs = {k.lower(): v for k, v in (exc.headers.items() if exc.headers else [])}
        except TimeoutError as exc:
            raise TimeoutError(f"{method} {path} timed out after {self.timeout:g}s") from exc
        except socket.timeout as exc:
            raise TimeoutError(f"{method} {path} timed out after {self.timeout:g}s") from exc
        except URLError as exc:
            reason = exc.reason
            if isinstance(reason, (TimeoutError, socket.timeout)):
                raise TimeoutError(
                    f"{method} {path} timed out after {self.timeout:g}s"
                ) from exc
            raise ConnectionError(f"{method} {path} failed: {reason}") from exc
        if len(body) > MAX_BODY_BYTES:
            raise ValueError(f"{method} {path} body exceeded {MAX_BODY_BYTES} bytes")
        return int(status), hdrs, body


def _json_object(body: bytes, label: str) -> dict[str, Any]:
    try:
        parsed = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ValueError(f"{label} is not JSON") from exc
    if not isinstance(parsed, dict):
        raise ValueError(f"{label} JSON must be an object")
    return parsed


def check_health(client: ProbeClient) -> tuple[CheckResult, dict[str, Any] | None]:
    try:
        status, headers, body = client.request("GET", "/health")
    except TimeoutError as exc:
        return CheckResult("health", False, str(exc), timeout=True), None
    except (ConnectionError, ValueError) as exc:
        return CheckResult("health", False, str(exc)), None
    if status in range(300, 400):
        return CheckResult("health", False, f"/health redirected with HTTP {status}"), None
    if status != 200:
        return (
            CheckResult("health", False, f"/health returned HTTP {status}", http_status=status),
            None,
        )
    cache = headers.get("cache-control", "")
    if "no-store" not in cache:
        return CheckResult("health", False, "/health missing Cache-Control: no-store"), None
    try:
        payload = _json_object(body, "/health")
    except ValueError as exc:
        return CheckResult("health", False, str(exc)), None
    missing = [field for field in ("status", *HEALTH_BOOL_FIELDS, "worker") if field not in payload]
    if missing:
        return CheckResult("health", False, f"/health missing fields: {', '.join(missing)}"), payload
    for field in HEALTH_BOOL_FIELDS:
        if not isinstance(payload[field], bool):
            return CheckResult("health", False, f"/health {field} must be a boolean"), payload
    if payload["database_ready"] is not True:
        return CheckResult("health", False, "/health database_ready is not true"), payload
    if payload["status"] != "ok":
        return (
            CheckResult(
                "health",
                False,
                f"/health status is {payload['status']!r}; HTTP 200 with a degraded worker is not ready",
            ),
            payload,
        )
    return CheckResult("health", True, "/health reports database ready and status ok"), payload


def check_worker(payload: dict[str, Any] | None, min_polls: int) -> CheckResult:
    if payload is None:
        return CheckResult("worker", False, "worker check skipped because /health failed")
    worker = payload.get("worker")
    if not isinstance(worker, dict):
        return CheckResult("worker", False, "/health worker must be an object")
    missing = [field for field in WORKER_FIELDS if field not in worker]
    if missing:
        return CheckResult("worker", False, f"worker missing fields: {', '.join(missing)}")
    if payload.get("worker_healthy") is not True:
        return CheckResult("worker", False, "worker_healthy is not true")
    if worker.get("running") is not True:
        return CheckResult("worker", False, "worker.running is not true")
    if worker.get("status") != "ok":
        return CheckResult("worker", False, f"worker.status is {worker.get('status')!r}")
    polls = worker.get("successful_polls")
    if not isinstance(polls, int) or isinstance(polls, bool) or polls < min_polls:
        return CheckResult(
            "worker",
            False,
            f"worker.successful_polls must be an integer >= {min_polls}",
        )
    failures = worker.get("consecutive_failures")
    if not isinstance(failures, int) or isinstance(failures, bool) or failures != 0:
        return CheckResult("worker", False, "worker.consecutive_failures must be 0")
    last_poll = worker.get("last_poll_at")
    if not isinstance(last_poll, str) or not last_poll:
        return CheckResult("worker", False, "worker.last_poll_at must be a non-empty string")
    return CheckResult(
        "worker",
        True,
        f"worker healthy after {polls} successful polls",
        successful_polls=polls,
        last_poll_at=last_poll,
    )


def check_safety(payload: dict[str, Any] | None, args: argparse.Namespace) -> CheckResult:
    if payload is None:
        return CheckResult("safety", False, "safety check skipped because /health failed")
    expected = {
        "simulation_only": not args.allow_external_delivery,
        "external_delivery": args.allow_external_delivery,
        "prospect_outreach": args.allow_prospect_outreach,
        "autonomous_outreach": args.allow_autonomous_outreach,
        "newsletters": args.allow_newsletters,
    }
    mismatches = []
    observed = {}
    for field, want in expected.items():
        observed[field] = payload.get(field)
        if payload.get(field) is not want:
            mismatches.append(f"{field}={payload.get(field)!r} expected {want!r}")
    if args.expect_unipile_v2 is not None:
        observed["unipile_v2"] = payload.get("unipile_v2")
        if payload.get("unipile_v2") is not args.expect_unipile_v2:
            mismatches.append(
                f"unipile_v2={payload.get('unipile_v2')!r} expected {args.expect_unipile_v2!r}"
            )
    else:
        observed["unipile_v2"] = payload.get("unipile_v2")
    if mismatches:
        return CheckResult("safety", False, "; ".join(mismatches), observed=observed)
    return CheckResult("safety", True, "safety switches match the expected posture", observed=observed)


def _expect_status(
    client: ProbeClient,
    name: str,
    path: str,
    expected: int,
    headers: dict[str, str] | None = None,
) -> tuple[CheckResult, dict[str, str]]:
    try:
        status, hdrs, _body = client.request("GET", path, headers=headers)
    except TimeoutError as exc:
        return CheckResult(name, False, str(exc), timeout=True), {}
    except (ConnectionError, ValueError) as exc:
        return CheckResult(name, False, str(exc)), {}
    if status in range(300, 400):
        return CheckResult(name, False, f"{path} redirected with HTTP {status}"), hdrs
    if status != expected:
        return CheckResult(name, False, f"{path} returned HTTP {status}, expected {expected}"), hdrs
    return CheckResult(name, True, f"{path} returned HTTP {expected}"), hdrs


def check_auth(client: ProbeClient, expect_oauth: bool, origin: str) -> list[CheckResult]:
    results: list[CheckResult] = []
    mcp, mcp_headers = _expect_status(client, "auth_mcp", "/mcp", 401)
    results.append(mcp)
    if mcp.ok and expect_oauth:
        challenge = mcp_headers.get("www-authenticate", "")
        expected = f'resource_metadata="{origin}/.well-known/oauth-protected-resource/mcp"'
        if expected not in challenge:
            results.append(
                CheckResult(
                    "auth_mcp_challenge",
                    False,
                    "/mcp 401 missing OAuth resource_metadata challenge",
                )
            )
        else:
            results.append(
                CheckResult("auth_mcp_challenge", True, "/mcp 401 includes OAuth discovery challenge")
            )
    overview, _ = _expect_status(client, "auth_overview", "/api/overview", 401)
    results.append(overview)
    console, _ = _expect_status(client, "auth_console", "/api/console/state", 401)
    results.append(console)
    return results


def check_oauth(client: ProbeClient, origin: str, expect_oauth: bool) -> list[CheckResult]:
    results: list[CheckResult] = []
    if not expect_oauth:
        for path, name in (
            (OAUTH_RESOURCE_PATH, "oauth_resource"),
            (OAUTH_AS_PATH, "oauth_authorization_server"),
        ):
            result, _ = _expect_status(client, name, path, 404)
            if result.ok:
                result.detail = f"{path} is absent on this origin"
            results.append(result)
        return results

    try:
        status, _headers, body = client.request("GET", OAUTH_RESOURCE_PATH)
    except TimeoutError as exc:
        return [CheckResult("oauth_resource", False, str(exc), timeout=True)]
    except (ConnectionError, ValueError) as exc:
        return [CheckResult("oauth_resource", False, str(exc))]
    if status != 200:
        results.append(
            CheckResult("oauth_resource", False, f"{OAUTH_RESOURCE_PATH} returned HTTP {status}")
        )
    else:
        try:
            meta = _json_object(body, OAUTH_RESOURCE_PATH)
        except ValueError as exc:
            results.append(CheckResult("oauth_resource", False, str(exc)))
        else:
            expected_resource = f"{origin}/mcp"
            expected_issuer = origin
            problems = []
            if meta.get("resource") != expected_resource:
                problems.append("resource mismatch")
            servers = meta.get("authorization_servers")
            if servers != [expected_issuer]:
                problems.append("authorization_servers mismatch")
            if meta.get("scopes_supported") != ["mcp:read", "mcp:write"]:
                problems.append("scopes_supported mismatch")
            if meta.get("bearer_methods_supported") != ["header"]:
                problems.append("bearer_methods_supported mismatch")
            if problems:
                results.append(CheckResult("oauth_resource", False, "; ".join(problems)))
            else:
                results.append(CheckResult("oauth_resource", True, "protected resource metadata matches origin"))

    try:
        status, _headers, body = client.request("GET", OAUTH_AS_PATH)
    except TimeoutError as exc:
        results.append(CheckResult("oauth_authorization_server", False, str(exc), timeout=True))
        return results
    except (ConnectionError, ValueError) as exc:
        results.append(CheckResult("oauth_authorization_server", False, str(exc)))
        return results
    if status != 200:
        results.append(
            CheckResult(
                "oauth_authorization_server",
                False,
                f"{OAUTH_AS_PATH} returned HTTP {status}",
            )
        )
        return results
    try:
        meta = _json_object(body, OAUTH_AS_PATH)
    except ValueError as exc:
        results.append(CheckResult("oauth_authorization_server", False, str(exc)))
        return results
    problems = []
    if meta.get("issuer") != origin:
        problems.append("issuer mismatch")
    if meta.get("authorization_endpoint") != f"{origin}/oauth/authorize":
        problems.append("authorization_endpoint mismatch")
    if meta.get("token_endpoint") != f"{origin}/oauth/token":
        problems.append("token_endpoint mismatch")
    if meta.get("code_challenge_methods_supported") != ["S256"]:
        problems.append("PKCE S256 required")
    if meta.get("grant_types_supported") != ["authorization_code", "refresh_token"]:
        problems.append("grant_types_supported mismatch")
    if problems:
        results.append(CheckResult("oauth_authorization_server", False, "; ".join(problems)))
    else:
        results.append(
            CheckResult(
                "oauth_authorization_server",
                True,
                "authorization server metadata matches origin",
            )
        )
    return results


def check_console(client: ProbeClient) -> CheckResult:
    try:
        status, headers, body = client.request("GET", "/")
    except TimeoutError as exc:
        return CheckResult("console", False, str(exc), timeout=True)
    except (ConnectionError, ValueError) as exc:
        return CheckResult("console", False, str(exc))
    if status != 200:
        return CheckResult("console", False, f"/ returned HTTP {status}")
    content_type = headers.get("content-type", "")
    if "text/html" not in content_type:
        return CheckResult("console", False, "/ did not return HTML")
    if b"Harksome" not in body and b"harksome" not in body.lower():
        return CheckResult("console", False, "/ HTML does not identify Harksome")
    return CheckResult("console", True, "console HTML is reachable")


def run_checks(origin: str, args: argparse.Namespace) -> dict[str, Any]:
    started = time.monotonic()
    client = ProbeClient(origin, args.timeout)
    expect_oauth = args.expect_oauth
    checks: list[CheckResult] = []

    health, payload = check_health(client)
    checks.append(health)
    checks.append(check_worker(payload, args.min_successful_polls))
    checks.append(check_safety(payload, args))
    checks.extend(check_auth(client, expect_oauth, origin))
    checks.extend(check_oauth(client, origin, expect_oauth))
    checks.append(check_console(client))

    elapsed_ms = int((time.monotonic() - started) * 1000)
    timed_out = any(item.extra.get("timeout") for item in checks)
    ok = all(item.ok for item in checks)
    return {
        "ok": ok,
        "target": origin,
        "expect_oauth": expect_oauth,
        "elapsed_ms": elapsed_ms,
        "timed_out": timed_out,
        "checks": [item.as_dict() for item in checks],
    }


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Read-only Harksome health, worker, safety, auth and OAuth monitor."
    )
    parser.add_argument("--url", help="Origin to probe, for example https://crm.example.invalid")
    parser.add_argument("--host", help="Bare HTTPS hostname; equivalent to --url https://HOST")
    parser.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_TIMEOUT,
        help=f"Per-request timeout in seconds (default {DEFAULT_TIMEOUT:g})",
    )
    parser.add_argument(
        "--min-successful-polls",
        type=int,
        default=1,
        help="Minimum worker.successful_polls required (default 1)",
    )
    oauth = parser.add_mutually_exclusive_group()
    oauth.add_argument(
        "--expect-oauth",
        dest="expect_oauth",
        action="store_true",
        default=None,
        help="Require OAuth discovery metadata",
    )
    oauth.add_argument(
        "--expect-no-oauth",
        dest="expect_oauth",
        action="store_false",
        help="Require OAuth discovery to be absent",
    )
    parser.add_argument(
        "--allow-external-delivery",
        action="store_true",
        help="Accept external_delivery true and simulation_only false",
    )
    parser.add_argument(
        "--allow-prospect-outreach",
        action="store_true",
        help="Accept prospect_outreach true",
    )
    parser.add_argument(
        "--allow-autonomous-outreach",
        action="store_true",
        help="Accept autonomous_outreach true",
    )
    parser.add_argument(
        "--allow-newsletters",
        action="store_true",
        help="Accept newsletters true",
    )
    v2 = parser.add_mutually_exclusive_group()
    v2.add_argument(
        "--expect-unipile-v2",
        dest="expect_unipile_v2",
        action="store_true",
        default=None,
        help="Require unipile_v2 true",
    )
    v2.add_argument(
        "--expect-no-unipile-v2",
        dest="expect_unipile_v2",
        action="store_false",
        help="Require unipile_v2 false",
    )
    parser.add_argument("--json", action="store_true", help="Write the report as JSON on stdout")
    return parser


def resolve_origin(args: argparse.Namespace) -> str:
    if args.url and args.host:
        raise UsageError("Use either --url or --host")
    if args.url:
        return parse_origin(args.url)
    if args.host:
        if not _bare_hostname(args.host) or "." not in args.host:
            raise UsageError("--host must be a bare HTTPS hostname")
        return parse_origin(f"https://{args.host}")
    return parse_origin(origin_from_env())


def format_report(report: dict[str, Any]) -> str:
    lines = [
        f"target: {report['target']}",
        f"result: {'ready' if report['ok'] else 'not ready'}",
        f"elapsed_ms: {report['elapsed_ms']}",
    ]
    for check in report["checks"]:
        mark = "PASS" if check["ok"] else "FAIL"
        lines.append(f"{mark} {check['name']}: {check['detail']}")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
        if args.timeout <= 0:
            raise UsageError("--timeout must be greater than 0")
        if args.min_successful_polls < 0:
            raise UsageError("--min-successful-polls must be >= 0")
        origin = resolve_origin(args)
        if args.expect_oauth is None:
            args.expect_oauth = expect_oauth_default(origin)
    except UsageError as exc:
        print(f"readiness: {exc}", file=sys.stderr)
        return 2
    except SystemExit as exc:
        code = exc.code
        return 2 if code not in (0, None) else 0

    report = run_checks(origin, args)
    if args.json:
        json.dump(report, sys.stdout, indent=2, sort_keys=True)
        sys.stdout.write("\n")
    else:
        sys.stdout.write(format_report(report))
    if report["ok"]:
        return 0
    return 1


if __name__ == "__main__":
    sys.exit(main())
