#!/usr/bin/env python3
"""Read-only external agent preflight for a Harksome workspace over MCP.

Verifies `tools/list`, `identity`, `workspace_list`, `capabilities`, `outreach_status`,
and sender readiness (`sender_list`) without reading customer records, mutating state,
or disclosing credentials, workspace names, or sender addresses.

Safety guarantees:
- Makes NO network requests on import or by default; pass `--run` explicitly to execute.
- Reads the MCP bearer token strictly from an environment variable (default `COMET_AGENT`),
  never from CLI flags, and scrubs token material from all output and errors.
- Enforces HTTPS (valid DNS hostname or loopback) or local loopback HTTP (`127.0.0.1`,
  `::1`, `localhost`) on exact path `/mcp`, refusing redirects and ambient proxies.
- Restricts MCP tool execution to a closed read-only preflight allowlist.
"""

import argparse
import contextlib
import ipaddress
import json
import os
import re
import ssl
import sys
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, HTTPSHandler, ProxyHandler, Request, build_opener
from uuid import UUID, uuid4


MCP_PROTOCOL_VERSION = "2025-11-25"
DEFAULT_TOKEN_ENV = "COMET_AGENT"
DEFAULT_TIMEOUT_SECS = 10.0
MIN_TIMEOUT_SECS = 1.0
MAX_TIMEOUT_SECS = 60.0
SENDER_PAGE_LIMIT = 100
MAX_SENDER_PAGES = 20
MAX_ERROR_TEXT_LEN = 200
MAX_DELEGATED_OPS_DISPLAY = 20

REQUIRED_PREFLIGHT_TOOLS = (
    "identity",
    "workspace_list",
    "capabilities",
    "outreach_status",
    "sender_list",
)

ALLOWED_READ_ONLY_TOOLS = frozenset(REQUIRED_PREFLIGHT_TOOLS)

_ENV_VAR_NAME_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]{0,127}$")
_HOST_LABEL_RE = re.compile(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?$")
_SLUG_RE = re.compile(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}$")
_TOOL_NAME_RE = re.compile(r"^[a-z][a-z0-9_]{0,63}$")
_BEARER_RE = re.compile(r"Bearer\s+\S+", re.IGNORECASE)
_RESOURCE_METADATA_RE = re.compile(r'resource_metadata="([^"]+)"')

_VALID_TRANSPORTS = frozenset({"simulation", "restricted"})
_VALID_SEND_MODES = frozenset({"deny", "review", "allow"})
_VALID_AUTONOMY_MODES = frozenset({
    "off",
    "none",
    "disabled",
    "deny",
    "manual",
    "review",
    "owner_review",
    "approval",
    "supervised",
    "assisted",
    "draft",
    "campaign",
    "autonomous",
})
_VALID_AVAILABILITY = frozenset({"simulation_only", "disabled", "live"})
_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "::1", "localhost"})

# Plain-English customer explanations for known server sender-readiness blocker codes.
BLOCKER_EXPLANATIONS = {
    "sender_disabled": "Sender is disabled in Settings -> Accounts & Unipile.",
    "live_providers_disabled": (
        "Server live delivery is turned off (simulation mode); no real messages can leave."
    ),
    "credential_ref_missing": (
        "Sender has no configured Unipile credential alias on the server."
    ),
    "credential_ref_not_unipile_alias": (
        "Sender credential reference is not a valid Unipile alias."
    ),
    "credential_ref_not_allowlisted": (
        "Sender credential alias is not allowlisted for this workspace on the server."
    ),
    "account_not_connected": (
        "No active provider account is connected for this sender yet."
    ),
    "account_disconnected": (
        "Provider account is disconnected; reconnect it in Settings -> Accounts & Unipile."
    ),
    "account_connecting": (
        "Provider account connection is still completing; check again after sync."
    ),
    "account_credentials_required": (
        "Provider account needs re-authentication in Settings -> Accounts & Unipile."
    ),
    "account_stopped": (
        "Provider account is stopped; reconnect it in Settings -> Accounts & Unipile."
    ),
    "account_restricted": (
        "Provider account is restricted by the provider; resolve before enabling sends."
    ),
    "linkedin_delivery_not_authorized": (
        "LinkedIn live delivery switch is off on the server."
    ),
    "channel_unsupported": "Sender channel is not supported for live outbound delivery.",
    "provider_type_unverified": (
        "Connected provider account type has not been verified yet; sync the account."
    ),
    "provider_type_channel_mismatch": (
        "Connected provider account type does not match the sender channel."
    ),
    "sender_identity_mismatch": (
        "Connected mailbox or profile identity does not match the configured sender."
    ),
    "sender_identity_unverified": (
        "Connected provider account did not report a verified sender identity."
    ),
    "sender_route_not_authorized": (
        "Sender is not authorized on an active server live test route or prospect sender list."
    ),
}


class ProbeError(RuntimeError):
    """Base error for customer preflight failures."""


class ProbeConfigError(ProbeError):
    """Invalid CLI flags, URL policy refusal, or missing/invalid bearer env var."""


class ProbePolicyError(ProbeError):
    """Refused non-allowlisted tool call, redirect, or unsafe transport attempt."""


class ProbeAuthError(ProbeError):
    """Authentication or authorization error (HTTP 401/403)."""

    def __init__(self, message, *, http_status=None, oauth_metadata_advertised=False):
        super().__init__(message)
        self.http_status = http_status
        self.oauth_metadata_advertised = oauth_metadata_advertised


class ProbeTransportError(ProbeError):
    """Network, TLS, timeout, HTTP, or JSON-RPC framing failure."""

    def __init__(self, message, *, http_status=None):
        super().__init__(message)
        self.http_status = http_status


class ProbeToolError(ProbeError):
    """Server returned an MCP tool error (`isError: true`)."""


class _NoRedirectHandler(HTTPRedirectHandler):
    """Refuse all HTTP 3xx redirects so bearer tokens are never forwarded elsewhere."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        if fp is not None:
            with contextlib.suppress(Exception):
                fp.close()
        raise ProbePolicyError(
            f"Refusing HTTP redirect ({code}) on MCP endpoint. "
            "Point directly at the canonical HTTPS or loopback /mcp URL."
        )


def scrub_secret(text, token=None):
    """Remove bearer credentials and control characters from diagnostic text."""
    if not isinstance(text, str):
        return ""
    cleaned = text
    if isinstance(token, str) and len(token) >= 4:
        cleaned = cleaned.replace(token, "[REDACTED]")
    cleaned = _BEARER_RE.sub("Bearer [REDACTED]", cleaned)
    cleaned = "".join(ch if (" " <= ch <= "~") else " " for ch in cleaned)
    cleaned = re.sub(r"\s+", " ", cleaned).strip()
    if len(cleaned) > MAX_ERROR_TEXT_LEN:
        cleaned = cleaned[: MAX_ERROR_TEXT_LEN - 3].rstrip() + "..."
    return cleaned


def validate_token_env_name(name):
    """Validate an environment variable name so raw tokens are never passed on the CLI."""
    if not isinstance(name, str) or not _ENV_VAR_NAME_RE.fullmatch(name):
        raise ProbeConfigError(
            "Invalid --token-env value: pass an environment variable name such as COMET_AGENT, "
            "never a raw bearer token."
        )
    return name


def load_bearer_token(token_env=DEFAULT_TOKEN_ENV, *, environ=None):
    """Read and validate the MCP bearer token strictly from `environ[token_env]`."""
    env_name = validate_token_env_name(token_env)
    env = os.environ if environ is None else environ
    token = env.get(env_name)
    if token is None or token == "":
        raise ProbeConfigError(
            f"Environment variable {env_name} is not set. "
            "Export your Harksome agent bearer token or OAuth access token before running."
        )
    if not isinstance(token, str) or any(
        ch.isspace() or ord(ch) < 0x20 or ord(ch) >= 0x7F for ch in token
    ):
        raise ProbeConfigError(
            f"Environment variable {env_name} contains whitespace or invalid control characters."
        )
    return token


def parse_uuid(value, label):
    """Validate a canonical UUID string."""
    if not isinstance(value, str) or value != value.strip() or len(value) != 36:
        raise ProbeConfigError(f"{label} must be a canonical 36-character UUID")
    try:
        parsed = UUID(value)
    except ValueError as exc:
        raise ProbeConfigError(f"{label} must be a canonical UUID") from exc
    if parsed.int == 0:
        raise ProbeConfigError(f"{label} must not be the nil UUID")
    return str(parsed)


def _is_ip_literal(host):
    try:
        ipaddress.ip_address(host)
    except ValueError:
        return False
    return True


def _is_valid_dns_hostname(host):
    if not host or len(host) > 253 or host.endswith("."):
        return False
    labels = host.split(".")
    if len(labels) < 2:
        return False
    if any(not _HOST_LABEL_RE.fullmatch(label) for label in labels):
        return False
    # Reject all-numeric final labels (e.g. IPv4-like strings).
    if labels[-1].isdigit():
        return False
    return True


def verify_mcp_url(url):
    """Validate that `url` is an HTTPS URL or local loopback HTTP URL on exact `/mcp`.

    Returns `(canonical_url, transport_security)` where `transport_security` is
    `"https"` or `"loopback_http"`.
    """
    if not isinstance(url, str) or not url.strip():
        raise ProbeConfigError("MCP endpoint URL is empty.")
    if url != url.strip() or any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in url):
        raise ProbeConfigError("MCP endpoint URL must not contain whitespace or control characters.")

    parts = urlsplit(url)
    scheme = parts.scheme.lower()
    if scheme not in ("https", "http"):
        raise ProbeConfigError(
            "MCP endpoint URL must use https:// (or http:// on local loopback only)."
        )
    if parts.username is not None or parts.password is not None:
        raise ProbeConfigError("MCP endpoint URL must not include embedded credentials.")
    if parts.query or parts.fragment:
        raise ProbeConfigError("MCP endpoint URL must not include a query string or fragment.")
    if parts.path != "/mcp":
        raise ProbeConfigError(
            "MCP endpoint URL path must be exact /mcp "
            "(for example https://harksome.example.invalid/mcp or http://127.0.0.1:4317/mcp)."
        )

    try:
        port = parts.port
    except ValueError as exc:
        raise ProbeConfigError("MCP endpoint URL has an invalid port.") from exc
    if port is not None and not (1 <= port <= 65535):
        raise ProbeConfigError("MCP endpoint URL port must be between 1 and 65535.")

    hostname = (parts.hostname or "").lower()
    if not hostname:
        raise ProbeConfigError("MCP endpoint URL is missing a hostname.")

    is_loopback = hostname in _LOOPBACK_HOSTS
    if scheme == "http":
        if not is_loopback:
            raise ProbeConfigError(
                "Plain HTTP is permitted on local loopback (127.0.0.1, ::1, localhost) only. "
                "Use https:// for remote Harksome deployments."
            )
        return url, "loopback_http"

    # scheme == "https"
    if not is_loopback:
        if _is_ip_literal(hostname):
            raise ProbeConfigError(
                "HTTPS MCP endpoint must use a DNS hostname or local loopback, not a raw IP address."
            )
        if not _is_valid_dns_hostname(hostname):
            raise ProbeConfigError(
                "HTTPS MCP endpoint requires a valid fully-qualified DNS hostname "
                "(for example https://harksome.example.invalid/mcp)."
            )
    return url, "https"


def resolve_endpoint_from_env(*, environ=None):
    """Resolve `/mcp` explicitly from `COMET_HOST` or `COMET_PORT` without silent defaults."""
    env = os.environ if environ is None else environ
    host = env.get("COMET_HOST")
    if host is not None and host != "":
        if not _is_valid_dns_hostname(host.lower()):
            raise ProbeConfigError(
                "COMET_HOST must be a bare HTTPS DNS hostname without scheme or path."
            )
        return verify_mcp_url(f"https://{host}/mcp")
    port_raw = env.get("COMET_PORT")
    if port_raw is not None and port_raw != "":
        try:
            port = int(port_raw)
        except ValueError as exc:
            raise ProbeConfigError("COMET_PORT must be an integer between 1 and 65535.") from exc
        if not (1 <= port <= 65535):
            raise ProbeConfigError("COMET_PORT must be between 1 and 65535.")
        return verify_mcp_url(f"http://127.0.0.1:{port}/mcp")
    raise ProbeConfigError(
        "Neither COMET_HOST nor COMET_PORT is set. "
        "Pass --url <MCP_URL> or export COMET_HOST / COMET_PORT with --from-env."
    )


def _sanitize_slug(value, default="unknown"):
    if isinstance(value, str):
        trimmed = value.strip()
        if _SLUG_RE.fullmatch(trimmed):
            return trimmed
    return default


def _parse_mcp_response_body(raw_bytes, content_type, expected_id, *, token=None):
    """Parse an MCP Streamable HTTP response in either JSON or SSE format."""
    ctype = (content_type or "").split(";", 1)[0].strip().lower()
    if ctype == "text/event-stream":
        text = raw_bytes.decode("utf-8", errors="replace")
        for line in text.splitlines():
            if not line.startswith("data:"):
                continue
            data_str = line[5:].strip()
            if not data_str or data_str == "[DONE]":
                continue
            try:
                envelope = json.loads(data_str)
            except json.JSONDecodeError:
                continue
            if isinstance(envelope, dict) and envelope.get("id") == expected_id:
                return envelope
        raise ProbeTransportError("SSE response stream ended without a matching JSON-RPC message.")

    try:
        envelope = json.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ProbeTransportError(
            "Server returned malformed JSON on /mcp."
        ) from exc
    if not isinstance(envelope, dict):
        raise ProbeTransportError("Server returned a non-object JSON-RPC envelope.")
    if envelope.get("id") != expected_id:
        raise ProbeTransportError("JSON-RPC response ID did not match the request.")
    return envelope


def _extract_tool_payload(result, tool_name, *, token=None):
    """Extract structured payload or sanitized error from an MCP `tools/call` result."""
    if not isinstance(result, dict):
        raise ProbeTransportError(f"Malformed MCP result for {tool_name}.")
    if result.get("isError") is True:
        err_msg = None
        structured = result.get("structuredContent")
        if isinstance(structured, dict) and isinstance(structured.get("error"), str):
            err_msg = structured["error"]
        else:
            content = result.get("content")
            if isinstance(content, list) and content and isinstance(content[0], dict):
                raw_text = content[0].get("text")
                if isinstance(raw_text, str):
                    with contextlib.suppress(json.JSONDecodeError):
                        parsed = json.loads(raw_text)
                        if isinstance(parsed, dict) and isinstance(parsed.get("error"), str):
                            err_msg = parsed["error"]
                    if err_msg is None:
                        err_msg = raw_text
        safe_err = scrub_secret(err_msg or f"{tool_name} was declined by the server.", token)
        raise ProbeToolError(safe_err)

    structured = result.get("structuredContent")
    if isinstance(structured, dict):
        return structured

    content = result.get("content")
    if isinstance(content, list) and content and isinstance(content[0], dict):
        raw_text = content[0].get("text")
        if isinstance(raw_text, str):
            try:
                parsed = json.loads(raw_text)
            except json.JSONDecodeError as exc:
                raise ProbeTransportError(
                    f"Server omitted structuredContent and returned non-JSON text for {tool_name}."
                ) from exc
            if isinstance(parsed, dict):
                return parsed

    raise ProbeTransportError(f"Server omitted structuredContent for {tool_name}.")


class McpPreflightClient:
    """Strict read-only Streamable HTTP MCP client for preflight verification."""

    def __init__(self, url, token, *, timeout=DEFAULT_TIMEOUT_SECS, opener=None):
        canonical_url, transport_security = verify_mcp_url(url)
        if not isinstance(token, str) or not token:
            raise ProbeConfigError("Missing bearer token.")
        self.url = canonical_url
        self.transport_security = transport_security
        self._token = token
        self.timeout = float(timeout)
        if opener is not None:
            self._opener = opener
        else:
            ssl_ctx = ssl.create_default_context()
            self._opener = build_opener(
                ProxyHandler({}),
                HTTPSHandler(context=ssl_ctx),
                _NoRedirectHandler(),
            )

    def _rpc(self, method, params, *, label):
        req_id = str(uuid4())
        payload = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        }
        body = json.dumps(payload).encode("utf-8")
        headers = {
            "Authorization": f"Bearer {self._token}",
            "MCP-Protocol-Version": MCP_PROTOCOL_VERSION,
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        req = Request(self.url, data=body, method="POST")
        for key, value in headers.items():
            req.add_unredirected_header(key, value)

        try:
            with self._opener.open(req, timeout=self.timeout) as resp:
                raw = resp.read()
                content_type = resp.headers.get("Content-Type", "")
        except ProbePolicyError:
            raise
        except HTTPError as exc:
            code = exc.code
            www_auth = exc.headers.get("WWW-Authenticate", "") if exc.headers else ""
            with contextlib.suppress(Exception):
                exc.close()
            if code == 401:
                oauth_hint = bool(_RESOURCE_METADATA_RE.search(www_auth))
                msg = (
                    "Authentication failed (HTTP 401). Check that the bearer token is active, "
                    "not expired or revoked, and belongs to an enabled agent."
                )
                if oauth_hint:
                    msg += " Server advertises OAuth protected-resource discovery metadata."
                raise ProbeAuthError(
                    msg, http_status=401, oauth_metadata_advertised=oauth_hint
                ) from None
            if code == 403:
                raise ProbeAuthError(
                    "Access forbidden (HTTP 403). /mcp requires an agent bearer token or MCP "
                    "OAuth access token; human owner tokens are rejected on /mcp.",
                    http_status=403,
                ) from None
            if 300 <= code < 400:
                raise ProbePolicyError(
                    f"Refusing HTTP redirect ({code}) on MCP endpoint."
                ) from None
            if code == 413:
                raise ProbeTransportError(
                    "Request exceeded the 128 KiB /mcp body limit (HTTP 413).",
                    http_status=413,
                ) from None
            if code in (404, 405):
                raise ProbeTransportError(
                    f"MCP endpoint rejected {label} (HTTP {code}). Verify the URL ends in /mcp.",
                    http_status=code,
                ) from None
            raise ProbeTransportError(
                f"Server returned HTTP {code} while calling {label}.",
                http_status=code,
            ) from None
        except (URLError, TimeoutError, OSError, ssl.SSLError) as exc:
            reason = scrub_secret(str(exc), self._token)
            raise ProbeTransportError(
                f"Could not reach MCP endpoint for {label}: {reason}"
            ) from None

        envelope = _parse_mcp_response_body(raw, content_type, req_id, token=self._token)
        if "error" in envelope:
            err_obj = envelope["error"]
            err_msg = (
                err_obj.get("message")
                if isinstance(err_obj, dict) and isinstance(err_obj.get("message"), str)
                else f"JSON-RPC error calling {label}"
            )
            raise ProbeTransportError(scrub_secret(err_msg, self._token))
        if "result" not in envelope:
            raise ProbeTransportError(f"JSON-RPC response missing result for {label}.")
        return envelope["result"]

    def list_tools(self):
        return self._rpc("tools/list", {}, label="tools/list")

    def call_read_only_tool(self, name, arguments=None):
        """Invoke a strictly allowlisted read-only preflight MCP tool."""
        if name not in ALLOWED_READ_ONLY_TOOLS:
            raise ProbePolicyError(
                f"Refusing non-preflight or mutating MCP tool {name!r}; "
                "customer_probe.py is strictly read-only."
            )
        args = dict(arguments or {})
        result = self._rpc(
            "tools/call",
            {"name": name, "arguments": args},
            label=name,
        )
        return _extract_tool_payload(result, name, token=self._token)


def _check_tools_list(client):
    raw = client.list_tools()
    if not isinstance(raw, dict) or not isinstance(raw.get("tools"), list):
        return {
            "status": "fail",
            "error": "tools/list returned a malformed tool catalog.",
        }

    tools = raw["tools"]
    if not tools:
        return {
            "status": "fail",
            "error": "tools/list returned an empty catalog.",
        }

    seen = set()
    duplicate_count = 0
    read_only_count = 0
    write_count = 0
    for item in tools:
        if not isinstance(item, dict) or not isinstance(item.get("name"), str) or not item["name"]:
            return {
                "status": "fail",
                "error": "tools/list contained a malformed tool entry.",
            }
        tname = item["name"]
        if tname in seen:
            duplicate_count += 1
        seen.add(tname)
        annotations = item.get("annotations")
        ro_hint = annotations.get("readOnlyHint") if isinstance(annotations, dict) else None
        if ro_hint is True:
            read_only_count += 1
        elif ro_hint is False:
            write_count += 1

    missing = [name for name in REQUIRED_PREFLIGHT_TOOLS if name not in seen]
    status = "pass"
    error = None
    if duplicate_count > 0:
        status = "fail"
        error = f"tools/list returned {duplicate_count} duplicate tool name(s)."
    elif missing:
        status = "fail"
        error = "tools/list is missing required preflight tools: " + ", ".join(missing)

    out = {
        "status": status,
        "total_tools": len(tools),
        "read_only_tools": read_only_count,
        "write_tools": write_count,
        "required_tools_present": len(missing) == 0,
        "missing_required_tools": missing,
    }
    if error:
        out["error"] = error
    return out


def _check_identity(client, *, workspace_id=None, expect_agent=None):
    args = {"workspace_id": workspace_id} if workspace_id else {}
    raw = client.call_read_only_tool("identity", args)

    if raw.get("human") is True:
        return {
            "status": "fail",
            "error": "Server reported a human/owner identity on /mcp; configure an agent token only.",
        }
    if raw.get("enabled") is False:
        return {
            "status": "fail",
            "error": "Agent identity is disabled on the server.",
        }

    try:
        actor_id = parse_uuid(raw.get("id"), "identity.id")
        actual_ws = parse_uuid(raw.get("workspace_id"), "identity.workspace_id")
    except ProbeConfigError as exc:
        return {"status": "fail", "error": f"Malformed identity UUID: {exc}"}

    can_write = raw.get("can_write")
    can_publish = raw.get("can_publish")
    send_mode = raw.get("send_mode")
    autonomy_mode = raw.get("autonomy_mode")
    transport = raw.get("transport")
    external_delivery = raw.get("external_delivery")
    administers = raw.get("administers", [])

    if not isinstance(can_write, bool) or not isinstance(can_publish, bool):
        return {"status": "fail", "error": "identity returned non-boolean permission flags."}
    if not isinstance(send_mode, str) or send_mode not in _VALID_SEND_MODES:
        return {"status": "fail", "error": "identity returned an unrecognized send_mode."}
    if autonomy_mode is not None and (
        not isinstance(autonomy_mode, str) or autonomy_mode not in _VALID_AUTONOMY_MODES
    ):
        return {"status": "fail", "error": "identity returned an unrecognized autonomy_mode."}
    if not isinstance(external_delivery, bool):
        return {"status": "fail", "error": "identity returned missing or non-boolean external_delivery."}
    if not isinstance(transport, str) or transport not in _VALID_TRANSPORTS:
        return {"status": "fail", "error": "identity returned an unrecognized transport mode."}
    if not isinstance(administers, list):
        return {"status": "fail", "error": "identity returned a malformed administers field."}

    if (external_delivery is False and transport != "simulation") or (
        external_delivery is True and transport != "restricted"
    ):
        return {
            "status": "fail",
            "error": (
                f"Inconsistent identity transport={transport} with "
                f"external_delivery={external_delivery}."
            ),
        }

    if workspace_id is not None and actual_ws != workspace_id:
        return {
            "status": "fail",
            "error": (
                f"Workspace mismatch: requested {workspace_id}, server resolved {actual_ws}."
            ),
        }
    if expect_agent is not None and actor_id != expect_agent:
        return {
            "status": "fail",
            "error": (
                f"Agent ID mismatch: expected {expect_agent}, server resolved {actor_id}."
            ),
        }

    return {
        "status": "pass",
        "actor_id": actor_id,
        "workspace_id": actual_ws,
        "can_write": can_write,
        "can_publish": can_publish,
        "send_mode": send_mode,
        "autonomy_mode": autonomy_mode or ("campaign" if send_mode == "allow" else "review"),
        "transport": transport,
        "external_delivery": external_delivery,
        "administered_agent_count": len(administers),
    }


def _check_workspace_list(client, *, target_workspace_id=None, identity_info=None):
    raw = client.call_read_only_tool("workspace_list", {})
    items = raw.get("items")
    if not isinstance(items, list) or not items:
        return {
            "status": "fail",
            "error": "workspace_list returned no accessible workspaces.",
        }

    workspace_actor_map = {}
    home_workspace_id = None
    for idx, entry in enumerate(items):
        if not isinstance(entry, dict):
            return {
                "status": "fail",
                "error": "workspace_list contained a malformed workspace entry.",
            }
        try:
            ws_id = parse_uuid(entry.get("id"), "workspace_list.items[].id")
            actor_id = parse_uuid(entry.get("actor_id"), "workspace_list.items[].actor_id")
        except ProbeConfigError as exc:
            return {"status": "fail", "error": f"Malformed workspace_list entry: {exc}"}
        if idx == 0:
            home_workspace_id = ws_id
        workspace_actor_map[ws_id] = actor_id

    active_ws = target_workspace_id or (
        identity_info.get("workspace_id") if isinstance(identity_info, dict) else None
    )
    active_listed = active_ws in workspace_actor_map if active_ws else None
    active_is_home = (active_ws == home_workspace_id) if (active_ws and home_workspace_id) else None

    status = "pass"
    error = None
    if active_ws and not active_listed:
        status = "fail"
        error = (
            f"Target workspace {active_ws} is not in workspace_list "
            f"({len(workspace_actor_map)} accessible workspace(s))."
        )
    elif (
        active_ws
        and isinstance(identity_info, dict)
        and identity_info.get("status") == "pass"
        and workspace_actor_map.get(active_ws) != identity_info.get("actor_id")
    ):
        status = "fail"
        error = "Actor ID in workspace_list does not match identity.id for the active workspace."

    out = {
        "status": status,
        "accessible_count": len(workspace_actor_map),
        "linked_workspace_count": max(0, len(workspace_actor_map) - 1),
        "home_workspace_id": home_workspace_id,
        "active_workspace_listed": active_listed,
        "active_workspace_is_home": active_is_home,
    }
    if error:
        out["error"] = error
    return out


def _check_capabilities(client, *, workspace_id=None, identity_info=None):
    args = {"workspace_id": workspace_id} if workspace_id else {}
    raw = client.call_read_only_tool("capabilities", args)

    try:
        cap_ws = parse_uuid(raw.get("workspace_id"), "capabilities.workspace_id")
        cap_actor = parse_uuid(raw.get("actor_id"), "capabilities.actor_id")
    except ProbeConfigError as exc:
        return {"status": "fail", "error": f"Malformed capabilities UUID: {exc}"}

    for field in (
        "subscription_active",
        "connection_read_only",
        "workspace_bound",
        "can_write",
        "can_publish",
    ):
        if not isinstance(raw.get(field), bool):
            return {
                "status": "fail",
                "error": f"capabilities returned missing or non-boolean {field}.",
            }

    send_mode = raw.get("send_mode")
    autonomy_mode = raw.get("autonomy_mode")
    if not isinstance(send_mode, str) or send_mode not in _VALID_SEND_MODES:
        return {"status": "fail", "error": "capabilities returned an unrecognized send_mode."}
    if not isinstance(autonomy_mode, str) or autonomy_mode not in _VALID_AUTONOMY_MODES:
        return {"status": "fail", "error": "capabilities returned an unrecognized autonomy_mode."}

    catalog = raw.get("catalog")
    if not isinstance(catalog, list):
        return {"status": "fail", "error": "capabilities returned a malformed catalog list."}

    delegations = raw.get("delegations")
    delegated_ops = []
    if delegations is not None:
        if not isinstance(delegations, dict):
            return {"status": "fail", "error": "capabilities returned a malformed delegations object."}
        raw_ops = delegations.get("operations", [])
        if not isinstance(raw_ops, list):
            return {"status": "fail", "error": "capabilities.delegations.operations is not a list."}
        # Only retain strictly valid static MCP tool identifiers; never keep grantor names or freeform text.
        delegated_ops = sorted(
            {op for op in raw_ops if isinstance(op, str) and _TOOL_NAME_RE.fullmatch(op)}
        )

    errors = []
    if workspace_id is not None and cap_ws != workspace_id:
        errors.append(
            f"capabilities resolved workspace {cap_ws} instead of requested {workspace_id}."
        )
    if isinstance(identity_info, dict) and identity_info.get("status") == "pass":
        if cap_ws != identity_info["workspace_id"]:
            errors.append("capabilities.workspace_id does not match identity.workspace_id.")
        if cap_actor != identity_info["actor_id"]:
            errors.append("capabilities.actor_id does not match identity.id.")
        if send_mode != identity_info["send_mode"]:
            errors.append("capabilities.send_mode does not match identity.send_mode.")
        if raw["can_write"] and not identity_info["can_write"]:
            errors.append("capabilities.can_write exceeded identity.can_write.")
        if raw["can_publish"] and not identity_info["can_publish"]:
            errors.append("capabilities.can_publish exceeded identity.can_publish.")
    if raw["connection_read_only"] and (raw["can_write"] or raw["can_publish"]):
        errors.append("capabilities reported write/publish access on a read-only OAuth scope.")
    if not raw["subscription_active"] and (raw["can_write"] or raw["can_publish"]):
        errors.append("capabilities reported write/publish access on an inactive subscription.")

    out = {
        "status": "fail" if errors else ("warn" if not raw["subscription_active"] else "pass"),
        "workspace_id": cap_ws,
        "actor_id": cap_actor,
        "subscription_active": raw["subscription_active"],
        "connection_read_only": raw["connection_read_only"],
        "workspace_bound": raw["workspace_bound"],
        "can_write": raw["can_write"],
        "can_publish": raw["can_publish"],
        "send_mode": send_mode,
        "autonomy_mode": autonomy_mode,
        "catalog_count": len(catalog),
        "delegated_operation_count": len(delegated_ops),
        "delegated_operations": delegated_ops,
    }
    if errors:
        out["error"] = " ".join(errors)
    # Keep only safe boolean cross-check snapshot from capabilities.outreach if present.
    cap_outreach = raw.get("outreach")
    if isinstance(cap_outreach, dict):
        out["_outreach_snapshot"] = {
            k: cap_outreach[k]
            for k in (
                "prospects_enabled",
                "autonomy_enabled",
                "resend_ready",
                "newsletter_broadcasts_enabled",
                "linkedin_authorized",
                "linkedin_inmail",
            )
            if isinstance(cap_outreach.get(k), bool)
        }
    return out


def _check_outreach_status(client, *, workspace_id=None, identity_info=None, capabilities_info=None):
    args = {"workspace_id": workspace_id} if workspace_id else {}
    raw = client.call_read_only_tool("outreach_status", args)

    bool_fields = (
        "prospects_enabled",
        "autonomy_enabled",
        "resend_ready",
        "newsletter_broadcasts_enabled",
        "linkedin_authorized",
        "linkedin_inmail",
        "manual_invitations",
        "can_write",
        "can_publish",
    )
    for field in bool_fields:
        if not isinstance(raw.get(field), bool):
            return {
                "status": "fail",
                "error": f"outreach_status returned missing or non-boolean {field}.",
            }

    send_mode = raw.get("send_mode")
    autonomy_mode = raw.get("autonomy_mode")
    if not isinstance(send_mode, str) or send_mode not in _VALID_SEND_MODES:
        return {"status": "fail", "error": "outreach_status returned an unrecognized send_mode."}
    if not isinstance(autonomy_mode, str) or autonomy_mode not in _VALID_AUTONOMY_MODES:
        return {"status": "fail", "error": "outreach_status returned an unrecognized autonomy_mode."}

    message_send = _sanitize_slug(raw.get("message_send"), default="unknown")
    newsletter_publish = _sanitize_slug(raw.get("newsletter_publish"), default="unknown")
    newsletter_provider = _sanitize_slug(raw.get("newsletter_provider"), default="unknown")

    errors = []
    if message_send != "simulation" or newsletter_publish != "simulation":
        errors.append(
            "outreach_status reported unexpected non-simulation status for "
            f"message_send={message_send} / newsletter_publish={newsletter_publish}."
        )
    if isinstance(identity_info, dict) and identity_info.get("status") == "pass":
        if send_mode != identity_info["send_mode"]:
            errors.append("outreach_status.send_mode does not match identity.send_mode.")
        if raw["can_write"] != identity_info["can_write"]:
            errors.append("outreach_status.can_write does not match identity.can_write.")
        if raw["can_publish"] != identity_info["can_publish"]:
            errors.append("outreach_status.can_publish does not match identity.can_publish.")
    if isinstance(capabilities_info, dict) and isinstance(
        capabilities_info.get("_outreach_snapshot"), dict
    ):
        for key, expected_val in capabilities_info["_outreach_snapshot"].items():
            if raw.get(key) != expected_val:
                errors.append(f"outreach_status.{key} disagreed with capabilities.outreach.{key}.")

    out = {
        "status": "fail" if errors else "pass",
        "prospects_enabled": raw["prospects_enabled"],
        "autonomy_enabled": raw["autonomy_enabled"],
        "resend_ready": raw["resend_ready"],
        "newsletter_broadcasts_enabled": raw["newsletter_broadcasts_enabled"],
        "newsletter_provider": newsletter_provider,
        "linkedin_authorized": raw["linkedin_authorized"],
        "linkedin_inmail": raw["linkedin_inmail"],
        "manual_invitations": raw["manual_invitations"],
        "can_write": raw["can_write"],
        "can_publish": raw["can_publish"],
        "send_mode": send_mode,
        "autonomy_mode": autonomy_mode,
        "message_send": message_send,
        "newsletter_publish": newsletter_publish,
    }
    if errors:
        out["error"] = " ".join(errors)
    return out


def _check_sender_readiness(client, *, workspace_id=None, identity_info=None):
    all_senders = []
    seen_sender_ids = set()
    seen_after_ids = set()
    after_id = None
    truncated = False
    live_senders = None
    external_delivery = None

    for page_index in range(MAX_SENDER_PAGES):
        args = {"limit": SENDER_PAGE_LIMIT}
        if workspace_id is not None:
            args["workspace_id"] = workspace_id
        if after_id is not None:
            args["after_id"] = after_id

        page = client.call_read_only_tool("sender_list", args)
        rows = page.get("senders")
        if not isinstance(rows, list):
            return {"status": "fail", "error": "sender_list returned a malformed senders list."}

        page_live = page.get("live_senders")
        page_ext = page.get("external_delivery")
        if not isinstance(page_live, int) or isinstance(page_live, bool) or page_live < 0:
            return {"status": "fail", "error": "sender_list returned an invalid live_senders count."}
        if not isinstance(page_ext, bool):
            return {"status": "fail", "error": "sender_list returned a non-boolean external_delivery."}
        if live_senders is None:
            live_senders = page_live
            external_delivery = page_ext

        for row in rows:
            if not isinstance(row, dict):
                return {"status": "fail", "error": "sender_list contained a malformed sender entry."}
            raw_id = row.get("id")
            if raw_id is not None:
                try:
                    sid = parse_uuid(raw_id, "sender_list.senders[].id")
                except ProbeConfigError as exc:
                    return {"status": "fail", "error": f"Malformed sender id: {exc}"}
                if sid in seen_sender_ids:
                    continue
                seen_sender_ids.add(sid)
            all_senders.append(row)

        if len(rows) < SENDER_PAGE_LIMIT:
            break
        next_after = page.get("after_id")
        if next_after is None:
            break
        try:
            next_after_uuid = parse_uuid(next_after, "sender_list.after_id")
        except ProbeConfigError as exc:
            return {"status": "fail", "error": f"Malformed sender_list pagination cursor: {exc}"}
        if next_after_uuid in seen_after_ids:
            return {
                "status": "fail",
                "error": "sender_list returned a non-advancing after_id pagination cursor.",
            }
        seen_after_ids.add(next_after_uuid)
        after_id = next_after_uuid
        if page_index + 1 == MAX_SENDER_PAGES:
            truncated = True

    counts_by_availability = {}
    counts_by_channel = {}
    counts_by_connection = {}
    blocker_counts = {}
    safe_senders = []
    ready_count = 0
    account_ready_count = 0
    has_actionable_warning = False

    for idx, row in enumerate(all_senders, start=1):
        channel = _sanitize_slug(row.get("channel"), default="unknown")
        provider = _sanitize_slug(row.get("provider"), default="unknown")
        enabled = row.get("enabled")
        availability = row.get("availability")
        connection_status = _sanitize_slug(row.get("connection_status"), default="unknown")
        account_ready = row.get("account_ready")
        ready_for_delivery = row.get("ready_for_delivery")
        credentials_configured = row.get("credentials_configured")
        daily_limit = row.get("daily_limit")

        if not isinstance(enabled, bool):
            return {"status": "fail", "error": "sender_list entry missing boolean enabled flag."}
        if not isinstance(availability, str) or availability not in _VALID_AVAILABILITY:
            return {"status": "fail", "error": "sender_list entry has invalid availability value."}
        for bfield, bval in (
            ("account_ready", account_ready),
            ("ready_for_delivery", ready_for_delivery),
            ("credentials_configured", credentials_configured),
        ):
            if not isinstance(bval, bool):
                return {
                    "status": "fail",
                    "error": f"sender_list entry missing boolean {bfield} flag.",
                }
        if daily_limit is not None and (
            not isinstance(daily_limit, int) or isinstance(daily_limit, bool) or daily_limit < 0
        ):
            return {"status": "fail", "error": "sender_list entry has invalid daily_limit."}

        raw_blockers = row.get("blockers", [])
        if not isinstance(raw_blockers, list):
            return {"status": "fail", "error": "sender_list entry has malformed blockers list."}
        blockers = sorted(
            {_sanitize_slug(b, default="unknown_blocker") for b in raw_blockers if isinstance(b, str)}
        )

        raw_actions = row.get("supported_actions", [])
        if not isinstance(raw_actions, list):
            return {"status": "fail", "error": "sender_list entry has malformed supported_actions."}
        supported_actions = sorted(
            {_sanitize_slug(a, default="unknown_action") for a in raw_actions if isinstance(a, str)}
        )

        counts_by_availability[availability] = counts_by_availability.get(availability, 0) + 1
        counts_by_channel[channel] = counts_by_channel.get(channel, 0) + 1
        counts_by_connection[connection_status] = counts_by_connection.get(connection_status, 0) + 1
        for code in blockers:
            blocker_counts[code] = blocker_counts.get(code, 0) + 1
            if code != "live_providers_disabled":
                has_actionable_warning = True

        if ready_for_delivery:
            ready_count += 1
        if account_ready:
            account_ready_count += 1
        if connection_status in ("reconnect_required", "disconnected"):
            has_actionable_warning = True

        # Strictly project non-disclosing readiness fields only (never address, name, or credential_ref).
        safe_senders.append(
            {
                "index": idx,
                "channel": channel,
                "provider": provider,
                "enabled": enabled,
                "availability": availability,
                "connection_status": connection_status,
                "account_ready": account_ready,
                "ready_for_delivery": ready_for_delivery,
                "credentials_configured": credentials_configured,
                "daily_limit": daily_limit,
                "blockers": blockers,
                "supported_actions": supported_actions,
            }
        )

    errors = []
    if (
        isinstance(identity_info, dict)
        and identity_info.get("status") == "pass"
        and external_delivery != identity_info["external_delivery"]
    ):
        errors.append(
            "sender_list.external_delivery disagreed with identity.external_delivery."
        )

    status = "fail" if errors else ("warn" if (has_actionable_warning or truncated) else "pass")
    out = {
        "status": status,
        "sender_count": len(safe_senders),
        "live_senders": live_senders if live_senders is not None else 0,
        "external_delivery": bool(external_delivery),
        "ready_for_delivery_count": ready_count,
        "account_ready_count": account_ready_count,
        "counts_by_availability": counts_by_availability,
        "counts_by_channel": counts_by_channel,
        "counts_by_connection_status": counts_by_connection,
        "blocker_counts": blocker_counts,
        "truncated": truncated,
        "senders": safe_senders,
    }
    if errors:
        out["error"] = " ".join(errors)
    return out


def _build_guidance(report):
    """Build clear, customer-understandable warnings, errors, and next steps."""
    checks = report["checks"]
    warnings = []
    errors = []
    next_steps = []

    for name in (
        "tools_list",
        "identity",
        "workspace_list",
        "capabilities",
        "outreach_status",
        "sender_readiness",
    ):
        entry = checks.get(name, {})
        if entry.get("status") == "fail" and entry.get("error"):
            errors.append(f"{name}: {entry['error']}")

    ident = checks.get("identity", {})
    caps = checks.get("capabilities", {})
    outreach = checks.get("outreach_status", {})
    senders = checks.get("sender_readiness", {})
    ws_list = checks.get("workspace_list", {})

    if ident.get("status") == "pass":
        if ident["external_delivery"]:
            next_steps.append(
                "Restricted live delivery is active on this workspace (`transport=restricted`). "
                "Verify approved senders, routes, and review/grant rules before sending."
            )
        else:
            next_steps.append(
                "Safe default: external delivery is off (`transport=simulation`). "
                "Simulated actions and plan previews stay inside Harksome."
            )

    if caps.get("status") in ("pass", "warn"):
        if not caps["subscription_active"]:
            warnings.append(
                "Organization subscription is inactive; new writes and dispatch claims are blocked."
            )
            next_steps.append(
                "Ask the organization owner to check subscription status in Workspaces -> Plan & Billing."
            )
        if caps["connection_read_only"]:
            next_steps.append(
                "OAuth connection is scoped to `mcp:read` (read-only). "
                "Re-authorize with `mcp:write` when you are ready for supervised writes."
            )
        elif not caps["can_write"] and caps["subscription_active"]:
            next_steps.append(
                "This agent currently has `can_write=no`. "
                "An owner can enable write access in Settings -> Connected agents."
            )
        elif caps["can_write"] and caps["send_mode"] == "deny":
            next_steps.append(
                "Messaging is blocked (`send_mode=deny`). "
                "To test a supervised simulated email, set the agent to Review in "
                "Settings -> Connected agents."
            )
        elif caps["can_write"] and caps["send_mode"] == "review":
            next_steps.append(
                "Ready for supervised testing: the agent can write records and queue simulated "
                "messages for human owner review (`send_mode=review`)."
            )
        elif caps["can_write"] and caps["send_mode"] == "allow":
            if ident.get("status") == "pass" and ident["external_delivery"]:
                next_steps.append(
                    f"Agent has `send_mode=allow` (`autonomy_mode={caps['autonomy_mode']}`). "
                    "Verify active scope, caps, and expiry in `grant_list` before unattended runs."
                )
            else:
                next_steps.append(
                    f"Agent has `send_mode=allow` (`autonomy_mode={caps['autonomy_mode']}`), "
                    "while external delivery remains off (`transport=simulation`)."
                )
        if caps["workspace_bound"]:
            next_steps.append(
                "OAuth token is bound to this single workspace (`workspace_bound=yes`)."
            )
        elif ws_list.get("status") == "pass" and ws_list.get("linked_workspace_count", 0) > 0:
            next_steps.append(
                "Multi-workspace agency agent detected: pass an explicit `workspace_id` from "
                "`workspace_list` on every tool call when operating in a client workspace."
            )

    if outreach.get("status") == "pass":
        if outreach["prospects_enabled"] and senders.get("status") in ("pass", "warn"):
            if senders.get("ready_for_delivery_count", 0) == 0:
                warnings.append(
                    "Prospect outreach is enabled, but 0 senders are currently ready for live delivery."
                )

    if senders.get("status") in ("pass", "warn"):
        if senders.get("sender_count", 0) == 0:
            next_steps.append(
                "No senders configured in this workspace yet. One-off simulated `message_send` "
                "works without a sender; campaign plans require an enabled sender."
            )
        if senders.get("truncated"):
            warnings.append(
                f"Sender listing reached the safety page cap ({MAX_SENDER_PAGES} pages); "
                "counts reflect the first retrieved pages only."
            )
        for code in sorted(senders.get("blocker_counts", {})):
            count = senders["blocker_counts"][code]
            explanation = BLOCKER_EXPLANATIONS.get(
                code,
                f"Sender reported server readiness blocker `{code}`.",
            )
            if code == "live_providers_disabled":
                next_steps.append(f"Sender note ({count} sender(s)): {explanation}")
            else:
                warnings.append(f"Sender blocker `{code}` ({count} sender(s)): {explanation}")

    if any(c.get("http_status") == 401 for c in checks.values() if isinstance(c, dict)):
        next_steps.append(
            "Verify the bearer token in the configured environment variable, confirm the agent is "
            "enabled in Settings -> Connected agents, or refresh/re-authorize an expired OAuth token."
        )
    if any(c.get("http_status") == 403 for c in checks.values() if isinstance(c, dict)):
        next_steps.append(
            "Generate an agent token (or OAuth MCP token) instead of a human owner token; "
            "/mcp rejects owner tokens with HTTP 403."
        )

    if errors:
        overall = "failed"
    elif warnings:
        overall = "ready_with_warnings"
    else:
        overall = "ready"

    return overall, warnings, errors, next_steps


def run_preflight(
    url,
    *,
    token_env=DEFAULT_TOKEN_ENV,
    workspace_id=None,
    expect_agent=None,
    timeout=DEFAULT_TIMEOUT_SECS,
    environ=None,
    opener=None,
):
    """Execute the 6 read-only MCP preflight checks against `url`.

    This function performs network I/O ONLY when explicitly invoked.
    """
    canonical_url, transport_security = verify_mcp_url(url)
    env_name = validate_token_env_name(token_env)
    token = load_bearer_token(env_name, environ=environ)

    target_ws = parse_uuid(workspace_id, "--workspace-id") if workspace_id is not None else None
    expected_actor = parse_uuid(expect_agent, "--expect-agent") if expect_agent is not None else None

    if not isinstance(timeout, (int, float)) or isinstance(timeout, bool):
        raise ProbeConfigError("--timeout must be a number in seconds.")
    if not (MIN_TIMEOUT_SECS <= float(timeout) <= MAX_TIMEOUT_SECS):
        raise ProbeConfigError(
            f"--timeout must be between {MIN_TIMEOUT_SECS:g} and {MAX_TIMEOUT_SECS:g} seconds."
        )

    client = McpPreflightClient(canonical_url, token, timeout=timeout, opener=opener)

    checks = {}
    fatal_stop = False

    def _run_step(key, fn):
        nonlocal fatal_stop
        if fatal_stop:
            checks[key] = {
                "status": "skipped",
                "reason": "Skipped after earlier authentication or transport failure.",
            }
            return None
        try:
            res = fn()
            checks[key] = res
            return res
        except ProbeAuthError as exc:
            fatal_stop = True
            checks[key] = {
                "status": "fail",
                "http_status": exc.http_status,
                "oauth_metadata_advertised": exc.oauth_metadata_advertised,
                "error": scrub_secret(str(exc), token),
            }
            return None
        except ProbePolicyError as exc:
            fatal_stop = True
            checks[key] = {
                "status": "fail",
                "error": scrub_secret(str(exc), token),
            }
            return None
        except ProbeTransportError as exc:
            fatal_stop = True
            entry = {"status": "fail", "error": scrub_secret(str(exc), token)}
            if exc.http_status is not None:
                entry["http_status"] = exc.http_status
            checks[key] = entry
            return None
        except ProbeToolError as exc:
            checks[key] = {
                "status": "fail",
                "error": scrub_secret(str(exc), token),
            }
            return None

    _run_step("tools_list", lambda: _check_tools_list(client))
    ident = _run_step(
        "identity",
        lambda: _check_identity(client, workspace_id=target_ws, expect_agent=expected_actor),
    )
    _run_step(
        "workspace_list",
        lambda: _check_workspace_list(
            client, target_workspace_id=target_ws, identity_info=ident
        ),
    )
    caps = _run_step(
        "capabilities",
        lambda: _check_capabilities(client, workspace_id=target_ws, identity_info=ident),
    )
    _run_step(
        "outreach_status",
        lambda: _check_outreach_status(
            client,
            workspace_id=target_ws,
            identity_info=ident,
            capabilities_info=caps,
        ),
    )
    _run_step(
        "sender_readiness",
        lambda: _check_sender_readiness(
            client, workspace_id=target_ws, identity_info=ident
        ),
    )

    # Remove internal cross-check scratch field before returning report.
    if isinstance(checks.get("capabilities"), dict):
        checks["capabilities"].pop("_outreach_snapshot", None)

    report = {
        "mode": "preflight",
        "read_only": True,
        "endpoint": canonical_url,
        "transport_security": transport_security,
        "token_env": env_name,
        "requested_workspace_id": target_ws,
        "expected_agent_id": expected_actor,
        "checks": checks,
    }
    overall, warnings, errors, next_steps = _build_guidance(report)
    report["overall"] = overall
    report["warnings"] = warnings
    report["errors"] = errors
    report["next_steps"] = next_steps
    return report


def _yn(value):
    return "yes" if value else "no"


def _onoff(value):
    return "on" if value else "off"


def _tag(status):
    return {
        "pass": "PASS",
        "warn": "WARN",
        "fail": "FAIL",
        "skipped": "SKIP",
    }.get(status, "INFO")


def format_report(report):
    """Render a clear, customer-understandable plain-text summary of a preflight report."""
    lines = [
        "Harksome External Agent Preflight (read-only)",
        "=============================================",
        f"Endpoint:   {report['endpoint']} ({report['transport_security']})",
        f"Auth env:   {report['token_env']} (bearer token redacted)",
    ]
    if report.get("requested_workspace_id"):
        lines.append(f"Target:     workspace {report['requested_workspace_id']}")
    else:
        lines.append("Target:     home / bound workspace (default)")

    if report.get("mode") == "dry_run":
        lines.extend(
            [
                "",
                "Dry Run (no network requests sent)",
                "----------------------------------",
                "Configuration validated locally. Re-run with --run to execute read-only MCP checks.",
            ]
        )
        return "\n".join(lines)

    lines.extend(["", "Checks", "------"])
    checks = report.get("checks", {})

    # 1. tools/list
    c = checks.get("tools_list", {})
    if c.get("status") == "pass":
        lines.append(
            f"[{_tag(c['status'])}] tools/list        "
            f"{c['total_tools']} tools advertised "
            f"({c['read_only_tools']} read-only, {c['write_tools']} write/action); "
            "required preflight tools present"
        )
    else:
        lines.append(
            f"[{_tag(c.get('status'))}] tools/list        {c.get('error') or c.get('reason', '')}"
        )

    # 2. identity
    c = checks.get("identity", {})
    if c.get("status") == "pass":
        lines.append(
            f"[{_tag(c['status'])}] identity          "
            f"actor={c['actor_id']} workspace={c['workspace_id']}"
        )
        lines.append(
            f"                         transport={c['transport']} "
            f"external_delivery={_yn(c['external_delivery'])} "
            f"can_write={_yn(c['can_write'])} can_publish={_yn(c['can_publish'])} "
            f"send_mode={c['send_mode']} autonomy_mode={c['autonomy_mode']}"
        )
    else:
        lines.append(
            f"[{_tag(c.get('status'))}] identity          {c.get('error') or c.get('reason', '')}"
        )

    # 3. workspace_list
    c = checks.get("workspace_list", {})
    if c.get("status") == "pass":
        role_note = ""
        if c.get("active_workspace_is_home") is True:
            role_note = "; active workspace is home"
        elif c.get("active_workspace_is_home") is False:
            role_note = "; active workspace is linked client"
        lines.append(
            f"[{_tag(c['status'])}] workspace_list    "
            f"{c['accessible_count']} accessible workspace(s) "
            f"(1 home, {c['linked_workspace_count']} linked){role_note}"
        )
    else:
        lines.append(
            f"[{_tag(c.get('status'))}] workspace_list    {c.get('error') or c.get('reason', '')}"
        )

    # 4. capabilities
    c = checks.get("capabilities", {})
    if c.get("status") in ("pass", "warn"):
        scope_label = "read-only (mcp:read)" if c["connection_read_only"] else "read-write"
        binding_label = (
            "single-workspace (OAuth)"
            if c["workspace_bound"]
            else "multi-workspace (direct bearer)"
        )
        sub_label = "active" if c["subscription_active"] else "inactive"
        lines.append(
            f"[{_tag(c['status'])}] capabilities      "
            f"subscription={sub_label} scope={scope_label} binding={binding_label}"
        )
        ops = c.get("delegated_operations", [])
        ops_note = ""
        if ops:
            shown = ops[:MAX_DELEGATED_OPS_DISPLAY]
            extra = len(ops) - len(shown)
            ops_note = " [" + ", ".join(shown) + (f", +{extra} more" if extra > 0 else "") + "]"
        lines.append(
            f"                         effective: can_write={_yn(c['can_write'])} "
            f"can_publish={_yn(c['can_publish'])} catalog={c['catalog_count']} "
            f"delegated_ops={c['delegated_operation_count']}{ops_note}"
        )
    else:
        lines.append(
            f"[{_tag(c.get('status'))}] capabilities      {c.get('error') or c.get('reason', '')}"
        )

    # 5. outreach_status
    c = checks.get("outreach_status", {})
    if c.get("status") == "pass":
        lines.append(
            f"[{_tag(c['status'])}] outreach_status   "
            f"prospects={_onoff(c['prospects_enabled'])} "
            f"autonomy={_onoff(c['autonomy_enabled'])} "
            f"resend={'ready' if c['resend_ready'] else 'not_ready'} "
            f"broadcasts={_onoff(c['newsletter_broadcasts_enabled'])} "
            f"linkedin={_onoff(c['linkedin_authorized'])} "
            f"inmail={_onoff(c['linkedin_inmail'])}"
        )
        lines.append(
            f"                         simulations: message_send={c['message_send']} "
            f"newsletter_publish={c['newsletter_publish']} "
            f"manual_invitations={_yn(c['manual_invitations'])}"
        )
    else:
        lines.append(
            f"[{_tag(c.get('status'))}] outreach_status   {c.get('error') or c.get('reason', '')}"
        )

    # 6. sender_readiness
    c = checks.get("sender_readiness", {})
    if c.get("status") in ("pass", "warn"):
        avail = c.get("counts_by_availability", {})
        lines.append(
            f"[{_tag(c['status'])}] sender_readiness  "
            f"{c['sender_count']} sender(s) "
            f"(live={avail.get('live', 0)}, "
            f"simulation_only={avail.get('simulation_only', 0)}, "
            f"disabled={avail.get('disabled', 0)}); "
            f"ready_for_delivery={c['ready_for_delivery_count']} "
            f"live_senders={c['live_senders']}"
        )
        for s in c.get("senders", []):
            blocker_text = ", ".join(s["blockers"]) if s["blockers"] else "none"
            limit_text = f" daily_limit={s['daily_limit']}" if s["daily_limit"] is not None else ""
            lines.append(
                f"                         - Sender #{s['index']}: "
                f"channel={s['channel']} provider={s['provider']} "
                f"availability={s['availability']} connection={s['connection_status']} "
                f"ready={_yn(s['ready_for_delivery'])}{limit_text} blockers={blocker_text}"
            )
    else:
        lines.append(
            f"[{_tag(c.get('status'))}] sender_readiness  {c.get('error') or c.get('reason', '')}"
        )

    overall_label = {
        "ready": "READY",
        "ready_with_warnings": "READY WITH WARNINGS",
        "failed": "FAILED",
    }.get(report.get("overall"), "UNKNOWN")

    lines.extend(["", "Summary & Next Steps", "--------------------", f"Overall: {overall_label}"])
    for err in report.get("errors", []):
        lines.append(f"- Error: {err}")
    for warn in report.get("warnings", []):
        lines.append(f"- Warning: {warn}")
    for step in report.get("next_steps", []):
        lines.append(f"- {step}")
    lines.append(
        "- Privacy note: No customer records, messages, workspace names, sender addresses, "
        "or bearer tokens were read or printed."
    )
    return "\n".join(lines)


def build_parser():
    parser = argparse.ArgumentParser(
        prog="customer_probe.py",
        description=(
            "Read-only external agent preflight for a Harksome workspace over MCP. "
            "Makes no network requests unless --run is explicitly supplied."
        ),
    )
    target_group = parser.add_mutually_exclusive_group()
    target_group.add_argument(
        "--url",
        default=None,
        help=(
            "Explicit Harksome MCP URL (HTTPS or loopback HTTP on exact /mcp, "
            "e.g. https://harksome.example.invalid/mcp or http://127.0.0.1:4317/mcp)"
        ),
    )
    target_group.add_argument(
        "--from-env",
        action="store_true",
        help="Resolve the /mcp endpoint from COMET_HOST (HTTPS) or COMET_PORT (loopback HTTP)",
    )
    parser.add_argument(
        "--run",
        action="store_true",
        help="Explicitly execute the read-only MCP preflight requests (dry-run validation if omitted)",
    )
    parser.add_argument(
        "--token-env",
        default=DEFAULT_TOKEN_ENV,
        help=f"Environment variable holding the MCP bearer token (default: {DEFAULT_TOKEN_ENV})",
    )
    parser.add_argument(
        "--workspace-id",
        default=None,
        help="Optional linked workspace UUID from workspace_list to probe instead of home workspace",
    )
    parser.add_argument(
        "--expect-agent",
        default=None,
        help="Optional expected agent UUID to verify against identity.id",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_TIMEOUT_SECS,
        help=f"Per-request HTTP timeout in seconds ({MIN_TIMEOUT_SECS:g}-{MAX_TIMEOUT_SECS:g}, default {DEFAULT_TIMEOUT_SECS:g})",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="as_json",
        help="Output sanitized machine-readable JSON instead of plain text",
    )
    return parser


def main(argv=None, *, environ=None, stdout=None, stderr=None, opener=None):
    out_stream = sys.stdout if stdout is None else stdout
    err_stream = sys.stderr if stderr is None else stderr
    env = os.environ if environ is None else environ

    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        return exc.code if isinstance(exc.code, int) else 2

    if not args.url and not args.from_env:
        print(
            "No network requests are sent by default.\n"
            "Specify --url <MCP_URL> (or --from-env) to validate configuration locally, "
            "and add --run to execute the read-only MCP preflight.\n"
            "Example:\n"
            "  export COMET_AGENT='<your-agent-or-oauth-token>'\n"
            "  python3 -B scripts/customer_probe.py --run --url https://harksome.example.invalid/mcp",
            file=err_stream,
        )
        return 2

    try:
        if args.url:
            canonical_url, transport_security = verify_mcp_url(args.url)
        else:
            canonical_url, transport_security = resolve_endpoint_from_env(environ=env)

        token_env = validate_token_env_name(args.token_env)
        load_bearer_token(token_env, environ=env)
        target_ws = (
            parse_uuid(args.workspace_id, "--workspace-id")
            if args.workspace_id is not None
            else None
        )
        expected_actor = (
            parse_uuid(args.expect_agent, "--expect-agent")
            if args.expect_agent is not None
            else None
        )
        if not (MIN_TIMEOUT_SECS <= args.timeout <= MAX_TIMEOUT_SECS):
            raise ProbeConfigError(
                f"--timeout must be between {MIN_TIMEOUT_SECS:g} and {MAX_TIMEOUT_SECS:g} seconds."
            )
    except ProbeConfigError as exc:
        print(f"Configuration error: {exc}", file=err_stream)
        return 2

    if not args.run:
        dry_report = {
            "mode": "dry_run",
            "read_only": True,
            "overall": "dry_run",
            "endpoint": canonical_url,
            "transport_security": transport_security,
            "token_env": token_env,
            "requested_workspace_id": target_ws,
            "expected_agent_id": expected_actor,
            "requests_sent": 0,
        }
        if args.as_json:
            print(json.dumps(dry_report, indent=2), file=out_stream)
        else:
            print(format_report(dry_report), file=out_stream)
        return 0

    report = run_preflight(
        canonical_url,
        token_env=token_env,
        workspace_id=target_ws,
        expect_agent=expected_actor,
        timeout=args.timeout,
        environ=env,
        opener=opener,
    )
    if args.as_json:
        print(json.dumps(report, indent=2), file=out_stream)
    else:
        print(format_report(report), file=out_stream)
    return 0 if report["overall"] in ("ready", "ready_with_warnings") else 1


if __name__ == "__main__":
    raise SystemExit(main())
