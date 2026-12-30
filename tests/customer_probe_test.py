#!/usr/bin/env python3
"""Unit and local loopback fixture tests for scripts/customer_probe.py.

Uses fictional fixtures only and never contacts external networks.
"""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
from pathlib import Path
import socket
import subprocess
import sys
import threading
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import customer_probe as probe


WORKSPACE_HOME = "11111111-1111-4111-8111-111111111111"
WORKSPACE_CLIENT = "22222222-2222-4222-8222-222222222222"
WORKSPACE_OTHER = "33333333-3333-4333-8333-333333333333"
AGENT_HOME = "44444444-4444-4444-8444-444444444444"
AGENT_LINKED = "55555555-5555-4555-8555-555555555555"
SENDER_1 = "66666666-6666-4666-8666-666666666666"
SENDER_2 = "77777777-7777-4777-8777-777777777777"
SENDER_3 = "88888888-8888-4888-8888-888888888888"

FICTIONAL_BEARER = "fictional-test-agent-bearer-0001"
FICTIONAL_OAUTH_BEARER = "cmt_oa_fictional_oauth_token_0002"


def default_tools_catalog():
    """Fictional MCP tools/list catalog matching Harksome tool annotations."""
    read_only = [
        "identity",
        "workspace_list",
        "capabilities",
        "outreach_status",
        "sender_list",
        "grant_list",
        "events_since",
        "wake_list",
    ]
    writable = [
        "contact_create",
        "message_send",
        "plan_preview",
        "plan_save",
    ]
    tools = []
    for name in read_only:
        tools.append(
            {
                "name": name,
                "description": f"Read-only tool {name}",
                "inputSchema": {"type": "object", "properties": {}, "additionalProperties": False},
                "annotations": {"readOnlyHint": True},
            }
        )
    for name in writable:
        tools.append(
            {
                "name": name,
                "description": f"Action tool {name}",
                "inputSchema": {"type": "object", "properties": {}, "additionalProperties": False},
                "annotations": {"readOnlyHint": False},
            }
        )
    return {"tools": tools}


def default_identity(**overrides):
    data = {
        "id": AGENT_HOME,
        "workspace_id": WORKSPACE_HOME,
        "agent": "Fictional Sim Agent",
        "can_write": True,
        "can_publish": False,
        "send_mode": "review",
        "autonomy_mode": "review",
        "administers": [],
        "transport": "simulation",
        "external_delivery": False,
    }
    data.update(overrides)
    return data


def default_workspace_list(items=None):
    if items is None:
        items = [
            {"id": WORKSPACE_HOME, "name": "Fictional Home Workspace", "actor_id": AGENT_HOME},
        ]
    return {"items": items}


def default_outreach_status(**overrides):
    data = {
        "prospects_enabled": False,
        "autonomy_enabled": False,
        "resend_ready": False,
        "newsletter_broadcasts_enabled": False,
        "newsletter_provider": "resend",
        "linkedin_authorized": False,
        "linkedin_inmail": False,
        "manual_invitations": True,
        "can_write": True,
        "can_publish": False,
        "send_mode": "review",
        "autonomy_mode": "review",
        "message_send": "simulation",
        "newsletter_publish": "simulation",
    }
    data.update(overrides)
    return data


def default_capabilities(**overrides):
    outreach = overrides.pop("outreach", default_outreach_status())
    data = {
        "workspace_id": WORKSPACE_HOME,
        "actor_id": AGENT_HOME,
        "subscription_active": True,
        "connection_read_only": False,
        "workspace_bound": False,
        "can_write": True,
        "can_publish": False,
        "autonomy_mode": "review",
        "send_mode": "review",
        "delegations": {
            "workspace_id": WORKSPACE_HOME,
            "agent_id": AGENT_HOME,
            "operations": [],
            "items": [],
        },
        "catalog": [t["name"] for t in default_tools_catalog()["tools"]],
        "outreach": outreach,
    }
    data.update(overrides)
    return data


def default_sender_entry(**overrides):
    data = {
        "id": SENDER_1,
        "name": "Fictional Simulation Mailbox",
        "channel": "email",
        "address": "sim.sender@example.invalid",
        "provider": "simulation",
        "enabled": True,
        "version": 1,
        "daily_limit": 50,
        "availability": "simulation_only",
        "connection_status": "simulation_only",
        "account_ready": False,
        "ready_for_delivery": False,
        "credentials_configured": False,
        "blockers": [],
        "supported_actions": ["simulate_email"],
        "unsupported_actions": [],
        "limits": {"mode": "simulation_only"},
    }
    data.update(overrides)
    return data


def default_sender_list(senders=None, **overrides):
    rows = [default_sender_entry()] if senders is None else senders
    data = {
        "senders": rows,
        "after_id": rows[-1]["id"] if rows else None,
        "live_senders": 0,
        "external_delivery": False,
    }
    data.update(overrides)
    return data


class LocalMcpFixture:
    """In-process loopback HTTP/MCP mock server for deterministic tests."""

    def __init__(self, handler_fn, *, expected_token=FICTIONAL_BEARER):
        self.handler_fn = handler_fn
        self.expected_token = expected_token
        self.requests = []
        self._lock = threading.Lock()
        self._server = None
        self._thread = None

    def __enter__(self):
        fixture = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                return

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                raw_body = self.rfile.read(length)
                auth_header = self.headers.get("Authorization", "")
                protocol = self.headers.get("MCP-Protocol-Version", "")
                accept = self.headers.get("Accept", "")
                try:
                    payload = json.loads(raw_body.decode("utf-8"))
                except Exception:
                    payload = None

                with fixture._lock:
                    fixture.requests.append(
                        {
                            "path": self.path,
                            "authorization": auth_header,
                            "protocol": protocol,
                            "accept": accept,
                            "payload": payload,
                        }
                    )

                status, headers, body = fixture.handler_fn(
                    path=self.path,
                    auth_header=auth_header,
                    protocol=protocol,
                    payload=payload,
                    fixture=fixture,
                )
                self.send_response(status)
                for key, val in headers.items():
                    self.send_header(key, val)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(
            target=self._server.serve_forever,
            kwargs={"poll_interval": 0.01},
            daemon=True,
        )
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=5)

    @property
    def port(self):
        return self._server.server_address[1]

    @property
    def url(self):
        return f"http://127.0.0.1:{self.port}/mcp"


def make_standard_handler(
    *,
    expected_token=FICTIONAL_BEARER,
    tools_result=None,
    tool_handlers=None,
    use_sse=False,
    omit_structured_content=False,
):
    """Build a JSON-RPC MCP responder with realistic Harksome framing."""
    handlers = dict(tool_handlers or {})

    def respond(path, auth_header, protocol, payload, fixture):
        if path != "/mcp":
            return 404, {"Content-Type": "text/plain"}, b"Not found"
        if auth_header != f"Bearer {expected_token}":
            return (
                401,
                {
                    "Content-Type": "application/json",
                    "WWW-Authenticate": (
                        'Bearer resource_metadata="https://harksome.example.invalid/'
                        '.well-known/oauth-protected-resource/mcp", error="invalid_token"'
                    ),
                },
                b"",
            )
        req_id = payload["id"]
        method = payload["method"]
        params = payload.get("params", {})

        if method == "tools/list":
            result = default_tools_catalog() if tools_result is None else tools_result
        elif method == "tools/call":
            name = params["name"]
            args = params.get("arguments", {})
            fn = handlers.get(name)
            if fn is not None:
                outcome = fn(args)
            elif name == "identity":
                outcome = default_identity()
            elif name == "workspace_list":
                outcome = default_workspace_list()
            elif name == "capabilities":
                outcome = default_capabilities()
            elif name == "outreach_status":
                outcome = default_outreach_status()
            elif name == "sender_list":
                outcome = default_sender_list()
            else:
                outcome = {"__mcp_error__": f"Unexpected tool {name}"}

            if isinstance(outcome, dict) and "__mcp_error__" in outcome:
                err_obj = {"error": outcome["__mcp_error__"]}
                result = {
                    "isError": True,
                    "content": [{"type": "text", "text": json.dumps(err_obj)}],
                    "structuredContent": err_obj,
                }
            else:
                result = {
                    "isError": False,
                    "content": [{"type": "text", "text": json.dumps(outcome)}],
                }
                if not omit_structured_content:
                    result["structuredContent"] = outcome
        else:
            envelope = {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": "Method not found"},
            }
            return 200, {"Content-Type": "application/json"}, json.dumps(envelope).encode("utf-8")

        envelope = {"jsonrpc": "2.0", "id": req_id, "result": result}
        if use_sse:
            body = (
                ": keepalive\n"
                f"data: {json.dumps(envelope)}\n\n"
            ).encode("utf-8")
            return 200, {"Content-Type": "text/event-stream"}, body
        return 200, {"Content-Type": "application/json"}, json.dumps(envelope).encode("utf-8")

    return respond


def run_cli(argv, *, env=None):
    out = io.StringIO()
    err = io.StringIO()
    rc = probe.main(argv, environ=env if env is not None else {}, stdout=out, stderr=err)
    return rc, out.getvalue(), err.getvalue()


class UrlAndConfigPolicyTest(unittest.TestCase):
    def test_accepts_https_and_loopback_http(self):
        valid_cases = [
            ("https://harksome.example.invalid/mcp", "https"),
            ("https://sub.harksome.example.invalid:8443/mcp", "https"),
            ("https://127.0.0.1:8443/mcp", "https"),
            ("https://localhost/mcp", "https"),
            ("http://127.0.0.1:4317/mcp", "loopback_http"),
            ("http://localhost:4317/mcp", "loopback_http"),
            ("http://[::1]:4317/mcp", "loopback_http"),
        ]
        for url, expected_security in valid_cases:
            canonical, sec = probe.verify_mcp_url(url)
            self.assertEqual(canonical, url)
            self.assertEqual(sec, expected_security)

    def test_rejects_non_loopback_http_and_malformed_urls(self):
        invalid_urls = [
            "",
            "   ",
            "http://harksome.example.invalid/mcp",
            "http://10.0.0.5:4317/mcp",
            "http://192.168.1.10:4317/mcp",
            "http://127.0.0.2:4317/mcp",
            "http://127.0.0.1.evil.example/mcp",
            "https://harksome.example.invalid",
            "https://harksome.example.invalid/",
            "https://harksome.example.invalid/mcp/",
            "https://harksome.example.invalid/api/command",
            "https://user:pass@harksome.example.invalid/mcp",
            "https://harksome.example.invalid/mcp?debug=1",
            "https://harksome.example.invalid/mcp#frag",
            "https://169.254.169.254/mcp",
            "https://10.0.0.1/mcp",
            "https://intranet/mcp",
            "http://127.0.0.1:0/mcp",
            "http://127.0.0.1:99999/mcp",
            "ftp://harksome.example.invalid/mcp",
            "file:///etc/passwd",
            "https://harksome.example.invalid/mcp\r\nX-Injected: 1",
        ]
        for bad in invalid_urls:
            with self.assertRaises(probe.ProbeConfigError, msg=bad):
                probe.verify_mcp_url(bad)

    def test_resolve_endpoint_from_env(self):
        url, sec = probe.resolve_endpoint_from_env(
            environ={"COMET_HOST": "harksome.example.invalid"}
        )
        self.assertEqual(url, "https://harksome.example.invalid/mcp")
        self.assertEqual(sec, "https")

        url, sec = probe.resolve_endpoint_from_env(environ={"COMET_PORT": "4391"})
        self.assertEqual(url, "http://127.0.0.1:4391/mcp")
        self.assertEqual(sec, "loopback_http")

        with self.assertRaises(probe.ProbeConfigError):
            probe.resolve_endpoint_from_env(environ={})
        for bad_host in ("https://harksome.example.invalid", "harksome.example.invalid/mcp", "singlelabel"):
            with self.assertRaises(probe.ProbeConfigError, msg=bad_host):
                probe.resolve_endpoint_from_env(environ={"COMET_HOST": bad_host})
        for bad_port in ("0", "70000", "notaport"):
            with self.assertRaises(probe.ProbeConfigError, msg=bad_port):
                probe.resolve_endpoint_from_env(environ={"COMET_PORT": bad_port})

    def test_token_env_validation_and_loading(self):
        self.assertEqual(
            probe.load_bearer_token("COMET_AGENT", environ={"COMET_AGENT": FICTIONAL_BEARER}),
            FICTIONAL_BEARER,
        )
        with self.assertRaises(probe.ProbeConfigError):
            probe.load_bearer_token("COMET_AGENT", environ={})
        with self.assertRaises(probe.ProbeConfigError):
            probe.load_bearer_token("COMET_AGENT", environ={"COMET_AGENT": "has space"})
        with self.assertRaises(probe.ProbeConfigError):
            probe.load_bearer_token("COMET_AGENT", environ={"COMET_AGENT": "line1\nline2"})
        for bad_env_name in ("cmt_123-456", "123_BAD", "BAD=VAR", ""):
            with self.assertRaises(probe.ProbeConfigError, msg=bad_env_name):
                probe.validate_token_env_name(bad_env_name)

    def test_no_requests_by_default_and_dry_run(self):
        with LocalMcpFixture(make_standard_handler()) as srv:
            # Bare CLI with no args makes zero requests and exits 2.
            rc, out, err = run_cli([], env={"COMET_AGENT": FICTIONAL_BEARER, "COMET_PORT": str(srv.port)})
            self.assertEqual(rc, 2)
            self.assertEqual(len(srv.requests), 0)
            self.assertIn("No network requests are sent by default", err)

            # Explicit --url WITHOUT --run validates locally and makes zero requests.
            rc, out, err = run_cli(["--url", srv.url], env={"COMET_AGENT": FICTIONAL_BEARER})
            self.assertEqual(rc, 0)
            self.assertEqual(len(srv.requests), 0)
            self.assertIn("Dry Run", out)
            self.assertNotIn(FICTIONAL_BEARER, out)

            # Dry-run with --json also sends zero requests.
            rc, out, err = run_cli(["--url", srv.url, "--json"], env={"COMET_AGENT": FICTIONAL_BEARER})
            self.assertEqual(rc, 0)
            self.assertEqual(len(srv.requests), 0)
            parsed = json.loads(out)
            self.assertEqual(parsed["mode"], "dry_run")
            self.assertEqual(parsed["requests_sent"], 0)

    def test_refuses_mutating_or_record_reading_tools_in_client(self):
        with LocalMcpFixture(make_standard_handler()) as srv:
            client = probe.McpPreflightClient(srv.url, FICTIONAL_BEARER)
            for forbidden in ("contact_create", "contact_search", "contact_context", "message_send", "events_since"):
                with self.assertRaises(probe.ProbePolicyError, msg=forbidden):
                    client.call_read_only_tool(forbidden, {})
            self.assertEqual(len(srv.requests), 0)

    def test_cli_rejects_raw_token_flag_and_subprocess_entry_works(self):
        script_path = str(Path(__file__).resolve().parents[1] / "scripts" / "customer_probe.py")
        with LocalMcpFixture(make_standard_handler()) as srv:
            # Passing a raw --token flag must fail argparse without sending requests.
            proc_bad = subprocess.run(
                [sys.executable, "-W", "error", "-B", script_path, "--run", "--url", srv.url, "--token", FICTIONAL_BEARER],
                capture_output=True,
                text=True,
                env={"PATH": "/usr/bin:/bin"},
                check=False,
            )
            self.assertEqual(proc_bad.returncode, 2)
            self.assertEqual(len(srv.requests), 0)

            # Bare invocation makes zero requests and exits 2.
            proc_bare = subprocess.run(
                [sys.executable, "-W", "error", "-B", script_path],
                capture_output=True,
                text=True,
                env={"PATH": "/usr/bin:/bin", "COMET_AGENT": FICTIONAL_BEARER, "COMET_PORT": str(srv.port)},
                check=False,
            )
            self.assertEqual(proc_bare.returncode, 2)
            self.assertEqual(len(srv.requests), 0)

            # Explicit --run against loopback succeeds cleanly via __main__.
            proc_ok = subprocess.run(
                [sys.executable, "-W", "error", "-B", script_path, "--run", "--url", srv.url],
                capture_output=True,
                text=True,
                env={"PATH": "/usr/bin:/bin", "COMET_AGENT": FICTIONAL_BEARER},
                check=False,
            )
            self.assertEqual(proc_ok.returncode, 0, msg=proc_ok.stderr + proc_ok.stdout)
            self.assertIn("Overall: READY", proc_ok.stdout)
            self.assertNotIn(FICTIONAL_BEARER, proc_ok.stdout + proc_ok.stderr)


class LocalFixturePreflightTest(unittest.TestCase):
    def test_simulation_workspace_preflight_happy_path_and_headers(self):
        with LocalMcpFixture(make_standard_handler()) as srv:
            rc, out, err = run_cli(
                ["--run", "--url", srv.url],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 0, msg=err + out)
            self.assertEqual(err, "")

            # Confirm exact read-only call sequence and protocol headers.
            called_methods = [
                (r["payload"]["method"], r["payload"].get("params", {}).get("name"))
                for r in srv.requests
            ]
            self.assertEqual(
                called_methods,
                [
                    ("tools/list", None),
                    ("tools/call", "identity"),
                    ("tools/call", "workspace_list"),
                    ("tools/call", "capabilities"),
                    ("tools/call", "outreach_status"),
                    ("tools/call", "sender_list"),
                ],
            )
            for req in srv.requests:
                self.assertEqual(req["authorization"], f"Bearer {FICTIONAL_BEARER}")
                self.assertEqual(req["protocol"], probe.MCP_PROTOCOL_VERSION)
                self.assertIn("application/json", req["accept"])

            self.assertIn("[PASS] tools/list", out)
            self.assertIn("[PASS] identity", out)
            self.assertIn("[PASS] workspace_list", out)
            self.assertIn("[PASS] capabilities", out)
            self.assertIn("[PASS] outreach_status", out)
            self.assertIn("[PASS] sender_readiness", out)
            self.assertIn("Overall: READY", out)
            self.assertIn("Safe default: external delivery is off", out)
            self.assertNotIn(FICTIONAL_BEARER, out)

    def test_sse_response_and_content_text_fallback(self):
        with LocalMcpFixture(
            make_standard_handler(
                expected_token=FICTIONAL_OAUTH_BEARER,
                use_sse=True,
                omit_structured_content=True,
            )
        ) as srv:
            rc, out, err = run_cli(
                ["--run", "--url", srv.url, "--token-env", "HARKSOME_MCP_TOKEN", "--json"],
                env={"HARKSOME_MCP_TOKEN": FICTIONAL_OAUTH_BEARER},
            )
            self.assertEqual(rc, 0, msg=err + out)
            report = json.loads(out)
            self.assertEqual(report["overall"], "ready")
            self.assertEqual(report["token_env"], "HARKSOME_MCP_TOKEN")
            self.assertEqual(report["checks"]["tools_list"]["total_tools"], 12)
            self.assertEqual(report["checks"]["identity"]["actor_id"], AGENT_HOME)

    def test_oauth_read_only_single_workspace_connection(self):
        def cap_handler(args):
            return default_capabilities(
                connection_read_only=True,
                workspace_bound=True,
                can_write=False,
                can_publish=False,
            )

        with LocalMcpFixture(
            make_standard_handler(
                expected_token=FICTIONAL_OAUTH_BEARER,
                tool_handlers={"capabilities": cap_handler},
            )
        ) as srv:
            rc, out, err = run_cli(
                ["--run", "--from-env", "--token-env", "HARKSOME_OAUTH"],
                env={"COMET_PORT": str(srv.port), "HARKSOME_OAUTH": FICTIONAL_OAUTH_BEARER},
            )
            self.assertEqual(rc, 0, msg=err + out)
            self.assertIn("scope=read-only (mcp:read)", out)
            self.assertIn("binding=single-workspace (OAuth)", out)
            self.assertIn("Re-authorize with `mcp:write`", out)

    def test_allow_mode_guidance_for_simulation_and_restricted_live(self):
        sim_handlers = {
            "identity": lambda _: default_identity(send_mode="allow", autonomy_mode="campaign"),
            "capabilities": lambda _: default_capabilities(
                send_mode="allow",
                autonomy_mode="campaign",
                outreach=default_outreach_status(send_mode="allow", autonomy_mode="campaign"),
            ),
            "outreach_status": lambda _: default_outreach_status(
                send_mode="allow", autonomy_mode="campaign"
            ),
        }
        with LocalMcpFixture(make_standard_handler(tool_handlers=sim_handlers)) as srv:
            rc, out, err = run_cli(
                ["--run", "--url", srv.url],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 0, msg=err + out)
            self.assertIn("while external delivery remains off", out)

        live_handlers = {
            "identity": lambda _: default_identity(
                send_mode="allow",
                autonomy_mode="autonomous",
                transport="restricted",
                external_delivery=True,
            ),
            "capabilities": lambda _: default_capabilities(
                send_mode="allow",
                autonomy_mode="autonomous",
                outreach=default_outreach_status(
                    send_mode="allow",
                    autonomy_mode="autonomous",
                    prospects_enabled=True,
                    autonomy_enabled=True,
                ),
            ),
            "outreach_status": lambda _: default_outreach_status(
                send_mode="allow",
                autonomy_mode="autonomous",
                prospects_enabled=True,
                autonomy_enabled=True,
            ),
            "sender_list": lambda _: default_sender_list(
                senders=[
                    default_sender_entry(
                        channel="email",
                        provider="unipile",
                        availability="live",
                        connection_status="connected",
                        account_ready=True,
                        ready_for_delivery=True,
                        credentials_configured=True,
                        supported_actions=["email_send"],
                    )
                ],
                live_senders=1,
                external_delivery=True,
            ),
        }
        with LocalMcpFixture(make_standard_handler(tool_handlers=live_handlers)) as srv:
            rc, out, err = run_cli(
                ["--run", "--url", srv.url],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 0, msg=err + out)
            self.assertIn("Verify active scope, caps, and expiry in `grant_list`", out)

    def test_agency_linked_workspace_targeting_and_workspace_list_arg_rules(self):
        seen_args = {}

        def record(name, response):
            def _fn(args):
                seen_args[name] = dict(args)
                return response
            return _fn

        handlers = {
            "identity": record(
                "identity",
                default_identity(
                    id=AGENT_LINKED,
                    workspace_id=WORKSPACE_CLIENT,
                    agent="Operator (linked from Agency)",
                    can_write=False,
                    send_mode="deny",
                ),
            ),
            "workspace_list": record(
                "workspace_list",
                default_workspace_list(
                    [
                        {"id": WORKSPACE_HOME, "name": "CANARY_AGENCY_HOME", "actor_id": AGENT_HOME},
                        {"id": WORKSPACE_CLIENT, "name": "CANARY_CLIENT_NAME", "actor_id": AGENT_LINKED},
                    ]
                ),
            ),
            "capabilities": record(
                "capabilities",
                default_capabilities(
                    workspace_id=WORKSPACE_CLIENT,
                    actor_id=AGENT_LINKED,
                    can_write=False,
                    send_mode="deny",
                    outreach=default_outreach_status(can_write=False, send_mode="deny"),
                ),
            ),
            "outreach_status": record(
                "outreach_status",
                default_outreach_status(can_write=False, send_mode="deny"),
            ),
            "sender_list": record("sender_list", default_sender_list(senders=[])),
        }

        with LocalMcpFixture(make_standard_handler(tool_handlers=handlers)) as srv:
            rc, out, err = run_cli(
                ["--run", "--url", srv.url, "--workspace-id", WORKSPACE_CLIENT, "--expect-agent", AGENT_LINKED],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 0, msg=err + out)
            self.assertEqual(seen_args["workspace_list"], {})
            self.assertEqual(seen_args["identity"], {"workspace_id": WORKSPACE_CLIENT})
            self.assertEqual(seen_args["capabilities"], {"workspace_id": WORKSPACE_CLIENT})
            self.assertEqual(seen_args["outreach_status"], {"workspace_id": WORKSPACE_CLIENT})
            self.assertEqual(seen_args["sender_list"]["workspace_id"], WORKSPACE_CLIENT)
            self.assertIn("2 accessible workspace(s) (1 home, 1 linked)", out)
            self.assertIn("active workspace is linked client", out)
            self.assertNotIn("CANARY_AGENCY_HOME", out)
            self.assertNotIn("CANARY_CLIENT_NAME", out)

    def test_paginated_senders_and_readiness_blockers_without_disclosing_pii(self):
        # Generate a full page of 100 simulation senders plus a second page with live/blocked senders.
        page1_rows = []
        for idx in range(1, probe.SENDER_PAGE_LIMIT + 1):
            sid = f"00000000-0000-4000-8000-{idx:012d}"
            page1_rows.append(
                default_sender_entry(
                    id=sid,
                    name=f"CANARY_SIM_SENDER_{idx}",
                    address=f"canary{idx}@secret-mailbox.invalid",
                )
            )
        page2_rows = [
            default_sender_entry(
                id=SENDER_2,
                name="CANARY_LIVE_OWNER_INBOX",
                address="founder.private@client-domain.invalid",
                channel="email",
                provider="unipile",
                enabled=True,
                availability="live",
                connection_status="connected",
                account_ready=True,
                ready_for_delivery=True,
                credentials_configured=True,
                blockers=[],
                supported_actions=["email_send"],
            ),
            default_sender_entry(
                id=SENDER_3,
                name="CANARY_LINKEDIN_EXEC",
                address="ACoAAA_CANARY_LINKEDIN_MEMBER",
                channel="linkedin",
                provider="unipile",
                enabled=True,
                availability="live",
                connection_status="reconnect_required",
                account_ready=False,
                ready_for_delivery=False,
                credentials_configured=True,
                blockers=["account_credentials_required", "linkedin_delivery_not_authorized"],
                supported_actions=["linkedin_message"],
            ),
        ]
        page_calls = []

        def sender_handler(args):
            page_calls.append(dict(args))
            if "after_id" not in args:
                return {
                    "senders": page1_rows,
                    "after_id": page1_rows[-1]["id"],
                    "live_senders": 1,
                    "external_delivery": True,
                }
            return {
                "senders": page2_rows,
                "after_id": page2_rows[-1]["id"],
                "live_senders": 1,
                "external_delivery": True,
            }

        handlers = {
            "identity": lambda _: default_identity(transport="restricted", external_delivery=True),
            "sender_list": sender_handler,
        }
        with LocalMcpFixture(make_standard_handler(tool_handlers=handlers)) as srv:
            rc, out, err = run_cli(
                ["--run", "--url", srv.url, "--json"],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 0, msg=err + out)
            self.assertEqual(len(page_calls), 2)
            self.assertEqual(page_calls[1]["after_id"], page1_rows[-1]["id"])
            report = json.loads(out)
            self.assertEqual(report["overall"], "ready_with_warnings")
            sr = report["checks"]["sender_readiness"]
            self.assertEqual(sr["status"], "warn")
            self.assertEqual(sr["sender_count"], probe.SENDER_PAGE_LIMIT + 2)
            self.assertEqual(sr["ready_for_delivery_count"], 1)
            self.assertEqual(sr["blocker_counts"]["account_credentials_required"], 1)
            self.assertEqual(sr["blocker_counts"]["linkedin_delivery_not_authorized"], 1)
            self.assertFalse(sr["truncated"])

            # Verify zero leakage of sender names or addresses in JSON output.
            for canary in (
                "CANARY_SIM_SENDER_1",
                "canary1@secret-mailbox.invalid",
                "CANARY_LIVE_OWNER_INBOX",
                "founder.private@client-domain.invalid",
                "CANARY_LINKEDIN_EXEC",
                "ACoAAA_CANARY_LINKEDIN_MEMBER",
            ):
                self.assertNotIn(canary, out)

    def test_privacy_canaries_never_disclosed_in_text_or_json(self):
        secret_token = "fictional-super-secret-canary-token-987654"
        canaries = [
            secret_token,
            "CANARY_AGENT_PERSON_NAME",
            "CANARY_WORKSPACE_CLIENT_CORP",
            "CANARY_GRANTOR_HUMAN_NAME",
            "CANARY_SENDER_DISPLAY_NAME",
            "ceo.canary@private-customer.invalid",
            "unipile:CANARY_CRED_ALIAS_01",
            "CANARY_CONTACT_NOTE_LEAK",
            "CANARY_FREEFORM_DELEGATION_TEXT",
        ]

        handlers = {
            "identity": lambda _: {
                **default_identity(agent="CANARY_AGENT_PERSON_NAME"),
                "extra_notes": "CANARY_CONTACT_NOTE_LEAK",
            },
            "workspace_list": lambda _: default_workspace_list(
                [{"id": WORKSPACE_HOME, "name": "CANARY_WORKSPACE_CLIENT_CORP", "actor_id": AGENT_HOME}]
            ),
            "capabilities": lambda _: default_capabilities(
                subscription_active=False,
                can_write=False,
                can_publish=False,
                delegations={
                    "workspace_id": WORKSPACE_HOME,
                    "agent_id": AGENT_HOME,
                    "operations": ["console_snapshot", "CANARY_FREEFORM_DELEGATION_TEXT"],
                    "items": [
                        {
                            "id": "99999999-9999-4999-8999-999999999999",
                            "operation": "console_snapshot",
                            "granted_by_name": "CANARY_GRANTOR_HUMAN_NAME",
                        }
                    ],
                },
            ),
            "sender_list": lambda _: default_sender_list(
                senders=[
                    {
                        **default_sender_entry(
                            name="CANARY_SENDER_DISPLAY_NAME",
                            address="ceo.canary@private-customer.invalid",
                        ),
                        "credential_ref": "unipile:CANARY_CRED_ALIAS_01",
                    }
                ]
            ),
        }

        with LocalMcpFixture(
            make_standard_handler(expected_token=secret_token, tool_handlers=handlers)
        ) as srv:
            for extra_args in ([], ["--json"]):
                rc, out, err = run_cli(
                    ["--run", "--url", srv.url, *extra_args],
                    env={"COMET_AGENT": secret_token},
                )
                self.assertEqual(rc, 0, msg=err + out)
                combined = out + err
                for canary in canaries:
                    self.assertNotIn(canary, combined, msg=f"Canary leaked: {canary}")
                self.assertIn("console_snapshot", combined)


class ErrorHandlingTest(unittest.TestCase):
    def test_http_401_with_oauth_metadata_stops_immediately(self):
        with LocalMcpFixture(make_standard_handler(expected_token="different-token")) as srv:
            rc, out, err = run_cli(
                ["--run", "--url", srv.url, "--json"],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 1)
            self.assertEqual(len(srv.requests), 1)
            report = json.loads(out)
            self.assertEqual(report["overall"], "failed")
            self.assertEqual(report["checks"]["tools_list"]["http_status"], 401)
            self.assertTrue(report["checks"]["tools_list"]["oauth_metadata_advertised"])
            self.assertEqual(report["checks"]["identity"]["status"], "skipped")
            self.assertNotIn(FICTIONAL_BEARER, out)

    def test_http_403_human_token_message(self):
        def forbid_handler(**kwargs):
            return 403, {"Content-Type": "text/plain"}, b"Forbidden"

        with LocalMcpFixture(forbid_handler) as srv:
            rc, out, err = run_cli(
                ["--run", "--url", srv.url],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 1)
            self.assertEqual(len(srv.requests), 1)
            self.assertIn("HTTP 403", out)
            self.assertIn("human owner tokens are rejected on /mcp", out)

    def test_http_413_and_503_and_redirect_refused(self):
        for status, extra_headers, expected_text in (
            (413, {}, "128 KiB"),
            (503, {}, "HTTP 503"),
            (302, {"Location": "https://other.example.invalid/mcp"}, "Refusing HTTP redirect"),
        ):
            def handler(status=status, extra_headers=extra_headers, **kwargs):
                return status, extra_headers, b""

            with LocalMcpFixture(handler) as srv:
                rc, out, err = run_cli(
                    ["--run", "--url", srv.url],
                    env={"COMET_AGENT": FICTIONAL_BEARER},
                )
                self.assertEqual(rc, 1, msg=f"status={status}")
                self.assertIn(expected_text, out, msg=f"status={status}")

    def test_malformed_json_and_jsonrpc_error(self):
        def bad_json(**kwargs):
            return 200, {"Content-Type": "application/json"}, b"{not-json"

        with LocalMcpFixture(bad_json) as srv:
            rc, out, _ = run_cli(["--run", "--url", srv.url], env={"COMET_AGENT": FICTIONAL_BEARER})
            self.assertEqual(rc, 1)
            self.assertIn("malformed JSON", out)

        def rpc_err(payload, **kwargs):
            env = {
                "jsonrpc": "2.0",
                "id": payload["id"],
                "error": {"code": -32600, "message": f"Bad request with {FICTIONAL_BEARER}"},
            }
            return 200, {"Content-Type": "application/json"}, json.dumps(env).encode("utf-8")

        with LocalMcpFixture(rpc_err) as srv:
            rc, out, _ = run_cli(["--run", "--url", srv.url], env={"COMET_AGENT": FICTIONAL_BEARER})
            self.assertEqual(rc, 1)
            self.assertNotIn(FICTIONAL_BEARER, out)
            self.assertIn("[REDACTED]", out)

    def test_missing_required_tools_fails_tools_list(self):
        partial = {"tools": [{"name": "identity", "annotations": {"readOnlyHint": True}}]}
        with LocalMcpFixture(make_standard_handler(tools_result=partial)) as srv:
            rc, out, _ = run_cli(
                ["--run", "--url", srv.url, "--json"],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 1)
            report = json.loads(out)
            self.assertEqual(report["checks"]["tools_list"]["status"], "fail")
            self.assertIn("sender_list", report["checks"]["tools_list"]["missing_required_tools"])

    def test_mcp_tool_error_scrubs_token_and_reports_workspace_list(self):
        handlers = {
            "identity": lambda _: {
                "__mcp_error__": f"This connection is scoped to one workspace ({FICTIONAL_BEARER})"
            },
            "capabilities": lambda _: {"__mcp_error__": "This connection is scoped to one workspace"},
            "outreach_status": lambda _: {"__mcp_error__": "This connection is scoped to one workspace"},
            "sender_list": lambda _: {"__mcp_error__": "This connection is scoped to one workspace"},
        }
        with LocalMcpFixture(make_standard_handler(tool_handlers=handlers)) as srv:
            rc, out, _ = run_cli(
                ["--run", "--url", srv.url, "--workspace-id", WORKSPACE_OTHER, "--json"],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 1)
            self.assertNotIn(FICTIONAL_BEARER, out)
            report = json.loads(out)
            self.assertEqual(report["checks"]["identity"]["status"], "fail")
            self.assertIn("[REDACTED]", report["checks"]["identity"]["error"])
            self.assertEqual(report["checks"]["workspace_list"]["status"], "fail")
            self.assertEqual(report["checks"]["workspace_list"]["accessible_count"], 1)

    def test_rejects_human_or_disabled_identity_and_cross_check_mismatches(self):
        bad_cases = [
            (
                "human_actor",
                {"identity": lambda _: default_identity(human=True)},
                "human/owner identity",
            ),
            (
                "disabled_actor",
                {"identity": lambda _: default_identity(enabled=False)},
                "disabled",
            ),
            (
                "transport_inconsistent",
                {"identity": lambda _: default_identity(transport="simulation", external_delivery=True)},
                "Inconsistent identity transport",
            ),
            (
                "capabilities_workspace_mismatch",
                {"capabilities": lambda _: default_capabilities(workspace_id=WORKSPACE_OTHER)},
                "capabilities.workspace_id does not match",
            ),
            (
                "sender_external_delivery_mismatch",
                {"sender_list": lambda _: default_sender_list(external_delivery=True, live_senders=1)},
                "sender_list.external_delivery disagreed",
            ),
            (
                "outreach_vs_capabilities_mismatch",
                {
                    "outreach_status": lambda _: default_outreach_status(prospects_enabled=True),
                    "capabilities": lambda _: default_capabilities(
                        outreach=default_outreach_status(prospects_enabled=False)
                    ),
                },
                "disagreed with capabilities.outreach",
            ),
        ]
        for name, handlers, expected_msg in bad_cases:
            with self.subTest(case=name):
                with LocalMcpFixture(make_standard_handler(tool_handlers=handlers)) as srv:
                    rc, out, _ = run_cli(
                        ["--run", "--url", srv.url],
                        env={"COMET_AGENT": FICTIONAL_BEARER},
                    )
                    self.assertEqual(rc, 1)
                    self.assertIn(expected_msg, out)

    def test_expect_agent_mismatch_fails(self):
        with LocalMcpFixture(make_standard_handler()) as srv:
            rc, out, _ = run_cli(
                ["--run", "--url", srv.url, "--expect-agent", AGENT_LINKED],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 1)
            self.assertIn("Agent ID mismatch", out)

    def test_cyclic_sender_pagination_fails_closed(self):
        full_page = [
            default_sender_entry(id=f"00000000-0000-4000-8000-{i:012d}")
            for i in range(1, probe.SENDER_PAGE_LIMIT + 1)
        ]

        def cyclic_senders(args):
            return {
                "senders": full_page,
                "after_id": full_page[-1]["id"],
                "live_senders": 0,
                "external_delivery": False,
            }

        with LocalMcpFixture(make_standard_handler(tool_handlers={"sender_list": cyclic_senders})) as srv:
            rc, out, _ = run_cli(
                ["--run", "--url", srv.url],
                env={"COMET_AGENT": FICTIONAL_BEARER},
            )
            self.assertEqual(rc, 1)
            self.assertIn("non-advancing after_id", out)

    def test_unreachable_loopback_port_reports_clean_transport_error(self):
        # Bind and close an ephemeral loopback socket to get an unused port cleanly.
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", 0))
            unused_port = sock.getsockname()[1]

        rc, out, err = run_cli(
            ["--run", "--url", f"http://127.0.0.1:{unused_port}/mcp", "--timeout", "2"],
            env={"COMET_AGENT": FICTIONAL_BEARER},
        )
        self.assertEqual(rc, 1)
        self.assertIn("Could not reach MCP endpoint", out)
        self.assertNotIn(FICTIONAL_BEARER, out + err)


if __name__ == "__main__":
    unittest.main()
