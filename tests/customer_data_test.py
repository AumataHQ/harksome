#!/usr/bin/env python3
"""Unit and loopback MCP simulator tests for scripts/customer_data.py.

Uses strictly fictional fixtures and an in-process loopback HTTP server mirroring
Harksome's Streamable HTTP `/mcp` contract (`src/mcp.rs` and `src/batch.rs`).
No external services, no database, and no third-party Python packages are used.
"""

from __future__ import annotations

import contextlib
import csv
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import stat
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch
from uuid import NAMESPACE_URL, uuid5

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import customer_data as cd  # noqa: E402

WORKSPACE_A = "11111111-1111-4111-8111-111111111111"
WORKSPACE_B = "22222222-2222-4222-8222-222222222222"
AGENT_A = "33333333-3333-4333-8333-333333333333"
AGENT_B = "44444444-4444-4444-8444-444444444444"
CONTACT_EXISTING = "55555555-5555-4555-8555-555555555551"
CONTACT_SUPPRESSED = "55555555-5555-4555-8555-555555555552"
CONTACT_CANONICAL = "55555555-5555-4555-8555-555555555553"
CONTACT_ALIAS = "55555555-5555-4555-8555-555555555554"
COMPANY_EXISTING = "66666666-6666-4666-8666-666666666661"
COMPANY_TWENTY = "66666666-6666-4666-8666-666666666662"
FICTIONAL_TOKEN = "harksome-fictional-agent-token-0001"
FICTIONAL_CUSTOM_TOKEN = "harksome-fictional-custom-token-0002"

# Strict allowed tool schemas mirrored from src/mcp.rs and src/batch.rs.
BATCH_TOOL_SCHEMAS = {
    "workspace_list": {
        "name": "workspace_list",
        "annotations": {"readOnlyHint": True},
        "inputSchema": {"type": "object", "properties": {}, "required": [], "additionalProperties": False},
    },
    "identity": {
        "name": "identity",
        "annotations": {"readOnlyHint": True},
        "inputSchema": {
            "type": "object",
            "properties": {"workspace_id": {"type": "string", "format": "uuid"}},
            "required": [],
            "additionalProperties": False,
        },
    },
    "capabilities": {
        "name": "capabilities",
        "annotations": {"readOnlyHint": True},
        "inputSchema": {
            "type": "object",
            "properties": {"workspace_id": {"type": "string", "format": "uuid"}},
            "required": [],
            "additionalProperties": False,
        },
    },
    "contact_bulk_upsert": {
        "name": "contact_bulk_upsert",
        "annotations": {"readOnlyHint": False},
        "inputSchema": {
            "type": "object",
            "properties": {
                "workspace_id": {"type": "string", "format": "uuid"},
                "request_id": {"type": "string"},
                "mode": {"type": "string"},
                "source": {"type": "string"},
                "overwrite_fields": {"type": "boolean"},
                "allow_alias_updates": {"type": "boolean"},
                "items": {"type": "array"},
            },
            "required": ["request_id", "items"],
            "additionalProperties": False,
        },
    },
    "company_bulk_upsert": {
        "name": "company_bulk_upsert",
        "annotations": {"readOnlyHint": False},
        "inputSchema": {
            "type": "object",
            "properties": {
                "workspace_id": {"type": "string", "format": "uuid"},
                "request_id": {"type": "string"},
                "mode": {"type": "string"},
                "merge_properties": {"type": "boolean"},
                "merge_contacts": {"type": "boolean"},
                "items": {"type": "array"},
            },
            "required": ["request_id", "items"],
            "additionalProperties": False,
        },
    },
    "contact_export": {
        "name": "contact_export",
        "annotations": {"readOnlyHint": True},
        "inputSchema": {
            "type": "object",
            "properties": {
                "workspace_id": {"type": "string", "format": "uuid"},
                "after_id": {"type": "string", "format": "uuid"},
                "limit": {"type": "integer"},
                "query": {"type": "string"},
                "suppressed": {"type": "boolean"},
                "updated_since": {"type": "string"},
                "include_aliases": {"type": "boolean"},
                "include_details": {"type": "boolean"},
            },
            "required": [],
            "additionalProperties": False,
        },
    },
    "company_export": {
        "name": "company_export",
        "annotations": {"readOnlyHint": True},
        "inputSchema": {
            "type": "object",
            "properties": {
                "workspace_id": {"type": "string", "format": "uuid"},
                "after_id": {"type": "string", "format": "uuid"},
                "limit": {"type": "integer"},
                "query": {"type": "string"},
                "stage": {"type": "string"},
                "updated_since": {"type": "string"},
            },
            "required": [],
            "additionalProperties": False,
        },
    },
}

CONTACT_ITEM_ALLOWED = frozenset({
    "external_id",
    "id",
    "email",
    "source",
    "name",
    "company",
    "notes",
    "suppressed",
    "overwrite_fields",
    "allow_alias_updates",
})

COMPANY_ITEM_ALLOWED = frozenset({
    "external_id",
    "id",
    "title",
    "stage",
    "notes",
    "parent_id",
    "domain",
    "website",
    "industry",
    "size",
    "location",
    "attributes",
    "contact_ids",
})


class MockHarksomeMcpState:
    """In-memory Harksome MCP simulator matching src/mcp.rs and src/batch.rs contracts."""

    def __init__(self):
        self.token = FICTIONAL_TOKEN
        self.workspace_id = WORKSPACE_A
        self.workspace_name = "Northwind Fictional Studio"
        self.agent_id = AGENT_A
        self.agent_name = "Fictional Migration Agent"
        self.can_write = True
        self.subscription_active = True
        self.connection_read_only = False
        self.external_delivery = False
        self.transport = "simulation"
        self.human = False
        self.enabled = True
        self.hosted_model = False
        self.use_sse = False
        self.redirect_next = False
        self.transient_503_remaining = 0
        self.break_export_cursor = False
        self.fail_upsert_after: int | None = None
        self.fail_upsert_status: int = 503
        self.upsert_attempts: int = 0
        self.on_upsert_request = None
        self.disabled_tools: set[str] = set()
        self.caps_omitted_tools: set[str] = set()
        self.calls: list[dict] = []
        self.max_body_bytes_seen = 0
        self.idempotency: dict[tuple[str, str], dict] = {}
        self.contacts: dict[str, dict] = {}
        self.companies: dict[str, dict] = {}
        self.aliases: dict[str, str] = {}  # dup_id -> canonical_id
        self._seq = 0

    def seed_default_workspace(self):
        self.contacts[CONTACT_EXISTING] = {
            "id": CONTACT_EXISTING,
            "name": "Ada Fictional",
            "email": "ada@northwind.example",
            "company": "Northwind Labs",
            "notes": "Initial onboarding note",
            "version": 1,
            "suppressed": False,
            "updated_at": "2026-06-01T10:00:00Z",
            "topics": ["product-updates"],
            "addresses": {"linkedin": "https://www.linkedin.com/in/ada-fictional/"},
            "record_ids": [COMPANY_EXISTING],
        }
        self.contacts[CONTACT_SUPPRESSED] = {
            "id": CONTACT_SUPPRESSED,
            "name": "Bram Optout",
            "email": "bram@northwind.example",
            "company": "Northwind Labs",
            "notes": "Opted out previously",
            "version": 2,
            "suppressed": True,
            "updated_at": "2026-06-01T10:05:00Z",
            "topics": [],
            "addresses": {},
            "record_ids": [],
        }
        self.contacts[CONTACT_CANONICAL] = {
            "id": CONTACT_CANONICAL,
            "name": "Clara Canonical",
            "email": "clara@solstice.example",
            "company": "Solstice Systems",
            "notes": "Primary record",
            "version": 3,
            "suppressed": False,
            "updated_at": "2026-06-01T10:10:00Z",
            "topics": [],
            "addresses": {},
            "record_ids": [],
        }
        self.contacts[CONTACT_ALIAS] = {
            "id": CONTACT_ALIAS,
            "name": "Clara Old",
            "email": "clara.old@solstice.example",
            "company": "Solstice Systems",
            "notes": "Merged duplicate",
            "version": 2,
            "suppressed": True,
            "updated_at": "2026-06-01T10:11:00Z",
            "topics": [],
            "addresses": {},
            "record_ids": [],
        }
        self.aliases[CONTACT_ALIAS] = CONTACT_CANONICAL

        self.companies[COMPANY_EXISTING] = {
            "id": COMPANY_EXISTING,
            "kind": "company",
            "title": "Northwind Labs",
            "stage": "customer",
            "notes": "Existing studio account",
            "parent_id": None,
            "properties": {
                "domain": "northwind.example",
                "website": "https://northwind.example",
                "industry": "Software",
                "tier": "enterprise",
            },
            "version": 1,
            "created_at": "2026-05-01T08:00:00Z",
            "updated_at": "2026-06-01T10:00:00Z",
            "contact_ids": [CONTACT_EXISTING],
            "child_count": 0,
        }
        self.companies[COMPANY_TWENTY] = {
            "id": COMPANY_TWENTY,
            "kind": "company",
            "title": "Solstice Systems",
            "stage": "prospect",
            "notes": "Migrated account",
            "parent_id": None,
            "properties": {
                "domain": "solstice.example",
                "industry": "Logistics",
                "twenty_id": "tw-co-9001",
            },
            "version": 2,
            "created_at": "2026-05-02T08:00:00Z",
            "updated_at": "2026-06-01T10:05:00Z",
            "contact_ids": [CONTACT_CANONICAL],
            "child_count": 0,
        }

    def _next_uuid(self, kind: str, seed: str) -> str:
        self._seq += 1
        return str(uuid5(NAMESPACE_URL, f"harksome-sim:{kind}:{self._seq}:{seed}"))

    def _visible_tools(self) -> list[dict]:
        return [
            schema for name, schema in BATCH_TOOL_SCHEMAS.items() if name not in self.disabled_tools
        ]

    def handle_jsonrpc(self, msg: dict) -> dict:
        req_id = msg.get("id")
        method = msg.get("method")
        params = msg.get("params") or {}
        self.calls.append({"method": method, "params": params})

        if method == "tools/list":
            return {"jsonrpc": "2.0", "id": req_id, "result": {"tools": self._visible_tools()}}

        if method != "tools/call":
            return {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "Unknown method"}}

        name = params.get("name")
        args = dict(params.get("arguments") or {})

        if name not in BATCH_TOOL_SCHEMAS or name in self.disabled_tools:
            return self._tool_error(req_id, "Unknown tool")

        schema_props = BATCH_TOOL_SCHEMAS[name]["inputSchema"]["properties"]
        for key in args:
            if key not in schema_props:
                return self._tool_error(req_id, f"Unknown argument: {key}")

        if name == "workspace_list":
            return self._tool_ok(
                req_id,
                {"items": [{"id": self.workspace_id, "name": self.workspace_name, "actor_id": self.agent_id}]},
            )

        ws = args.pop("workspace_id", self.workspace_id)
        if ws != self.workspace_id:
            return self._tool_error(req_id, "Agent is not authorized for this workspace")

        if name == "identity":
            out = {
                "id": self.agent_id,
                "workspace_id": self.workspace_id,
                "agent": self.agent_name,
                "human": self.human,
                "enabled": self.enabled,
                "can_write": self.can_write,
                "can_publish": False,
                "send_mode": "review",
                "autonomy_mode": "review",
                "administers": [],
                "transport": self.transport,
                "external_delivery": self.external_delivery,
            }
            if self.hosted_model:
                out["hosted_model"] = True
            return self._tool_ok(req_id, out)

        if name == "capabilities":
            catalog = [
                t["name"]
                for t in self._visible_tools()
                if t["name"] not in self.caps_omitted_tools
                and (not self.connection_read_only or t["annotations"]["readOnlyHint"])
            ]
            return self._tool_ok(
                req_id,
                {
                    "workspace_id": self.workspace_id,
                    "actor_id": self.agent_id,
                    "subscription_active": self.subscription_active,
                    "connection_read_only": self.connection_read_only,
                    "workspace_bound": False,
                    "can_write": self.subscription_active and self.can_write and not self.connection_read_only,
                    "can_publish": False,
                    "autonomy_mode": "review",
                    "send_mode": "review",
                    "delegations": {"operations": []},
                    "catalog": catalog,
                    "outreach": {"prospects_enabled": False, "autonomy_enabled": False},
                },
            )

        if name == "contact_export":
            return self._handle_contact_export(req_id, args)
        if name == "company_export":
            return self._handle_company_export(req_id, args)
        if name == "contact_bulk_upsert":
            return self._handle_contact_bulk_upsert(req_id, args)
        if name == "company_bulk_upsert":
            return self._handle_company_bulk_upsert(req_id, args)
        return self._tool_error(req_id, "Unknown tool")

    def _tool_ok(self, req_id, content: dict) -> dict:
        return {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{"type": "text", "text": json.dumps(content)}],
                "structuredContent": content,
                "isError": False,
            },
        }

    def _tool_error(self, req_id, message: str) -> dict:
        payload = {"error": message}
        return {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{"type": "text", "text": json.dumps(payload)}],
                "structuredContent": payload,
                "isError": True,
            },
        }

    def _handle_contact_export(self, req_id, args: dict) -> dict:
        after_id = args.get("after_id")
        limit = int(args.get("limit", 50))
        include_aliases = bool(args.get("include_aliases", False))
        include_details = bool(args.get("include_details", True))
        suppressed_filter = args.get("suppressed")
        query = (args.get("query") or "").strip().lower()

        rows = []
        for cid in sorted(self.contacts):
            if after_id and cid <= after_id:
                continue
            c = self.contacts[cid]
            is_alias = cid in self.aliases
            if is_alias and not include_aliases:
                continue
            if suppressed_filter is not None and bool(c["suppressed"]) != bool(suppressed_filter):
                continue
            if query and query not in f"{c['name']} {c['company']} {c['email']}".lower():
                continue
            entry = {
                "id": c["id"],
                "name": c["name"],
                "email": c["email"],
                "company": c["company"],
                "notes": c["notes"],
                "version": c["version"],
                "suppressed": c["suppressed"],
                "updated_at": c["updated_at"],
                "canonical_contact_id": self.aliases.get(cid, cid),
                "is_alias": is_alias,
                "aliases": [
                    {
                        "id": str(uuid5(NAMESPACE_URL, f"alias:{dup}")),
                        "contact_id": dup,
                        "email": self.contacts[dup]["email"],
                        "merged_at": "2026-06-01T10:12:00Z",
                    }
                    for dup, canon in sorted(self.aliases.items())
                    if canon == cid
                ],
            }
            if include_details:
                entry["topics"] = list(c.get("topics") or [])
                entry["addresses"] = dict(c.get("addresses") or {})
                entry["record_ids"] = list(c.get("record_ids") or [])
            rows.append(entry)

        has_more = len(rows) > limit
        page = rows[:limit]
        next_after = page[-1]["id"] if has_more and page else None
        if self.break_export_cursor and has_more:
            next_after = after_id or page[0]["id"]
        return self._tool_ok(
            req_id,
            {"contacts": page, "count": len(page), "has_more": has_more, "after_id": next_after},
        )

    def _handle_company_export(self, req_id, args: dict) -> dict:
        after_id = args.get("after_id")
        limit = int(args.get("limit", 50))
        stage_filter = args.get("stage")
        query = (args.get("query") or "").strip().lower()

        rows = []
        for cid in sorted(self.companies):
            if after_id and cid <= after_id:
                continue
            comp = self.companies[cid]
            if stage_filter and comp["stage"] != stage_filter:
                continue
            dom = comp["properties"].get("domain", "")
            if query and query not in f"{comp['title']} {comp['notes']} {dom}".lower():
                continue
            rows.append(json.loads(json.dumps(comp)))

        has_more = len(rows) > limit
        page = rows[:limit]
        next_after = page[-1]["id"] if has_more and page else None
        if self.break_export_cursor and has_more:
            next_after = after_id or page[0]["id"]
        return self._tool_ok(
            req_id,
            {"companies": page, "count": len(page), "has_more": has_more, "after_id": next_after},
        )

    def _handle_contact_bulk_upsert(self, req_id, args: dict) -> dict:
        if self.connection_read_only or not self.can_write or not self.subscription_active:
            return self._tool_error(req_id, "Write access denied")
        request_id = args.get("request_id")
        items = args.get("items") or []
        if not request_id or not items or len(items) > 100:
            return self._tool_error(req_id, "Invalid request_id or items")

        idem_key = ("contact_bulk_upsert", request_id)
        if idem_key in self.idempotency:
            saved = json.loads(json.dumps(self.idempotency[idem_key]))
            replayed_count = 0
            for r in saved["results"]:
                if r.get("ok"):
                    r["replayed"] = True
                    replayed_count += 1
            saved["summary"]["replayed"] = replayed_count
            return self._tool_ok(req_id, saved)

        mode = args.get("mode", "upsert")
        default_source = args.get("source") or "bulk_import"
        default_overwrite = bool(args.get("overwrite_fields", False))
        default_allow_alias = bool(args.get("allow_alias_updates", False))

        results = []
        counts = {"created": 0, "updated": 0, "unchanged": 0, "replayed": 0, "failed": 0}
        for idx, item in enumerate(items):
            unknown = set(item.keys()) - CONTACT_ITEM_ALLOWED
            if unknown:
                return self._tool_error(req_id, f"Unknown argument in contact item: {sorted(unknown)}")
            if item.get("suppressed") is False:
                counts["failed"] += 1
                results.append({
                    "index": idx,
                    "external_id": item.get("external_id"),
                    "ok": False,
                    "status": "error",
                    "replayed": False,
                    "error": "Bulk import cannot clear suppression",
                })
                continue

            ext_id = item.get("external_id")
            explicit_id = item.get("id")
            supplied_email = item.get("email")
            src = item.get("source") or default_source
            overwrite = bool(item.get("overwrite_fields", default_overwrite))
            allow_alias = bool(item.get("allow_alias_updates", default_allow_alias))

            lookup_email = supplied_email
            if not lookup_email and not explicit_id and ext_id:
                lookup_email = cd.derive_missing_email_placeholder(src, ext_id)

            existing = None
            aliased_from = None
            if explicit_id:
                if explicit_id in self.aliases:
                    aliased_from = explicit_id
                    existing = self.contacts.get(self.aliases[explicit_id])
                else:
                    existing = self.contacts.get(explicit_id)
            elif lookup_email:
                for cid, c in self.contacts.items():
                    if c["email"].lower() == lookup_email.lower():
                        if cid in self.aliases:
                            aliased_from = cid
                            existing = self.contacts[self.aliases[cid]]
                        else:
                            existing = c
                        break

            if existing is not None:
                if mode == "create_only":
                    counts["failed"] += 1
                    results.append({
                        "index": idx,
                        "external_id": ext_id,
                        "ok": False,
                        "status": "error",
                        "replayed": False,
                        "error": "Contact already exists",
                    })
                    continue
                if aliased_from and not allow_alias:
                    counts["unchanged"] += 1
                    results.append({
                        "index": idx,
                        "external_id": ext_id,
                        "ok": True,
                        "status": "unchanged",
                        "replayed": False,
                        "id": existing["id"],
                        "version": existing["version"],
                        "aliased_from": aliased_from,
                        "alias_conflict": True,
                        "contact": dict(existing),
                    })
                    continue
                changed = False
                for field in ("name", "company", "notes"):
                    val = (item.get(field) or "").strip()
                    if val and val != existing[field]:
                        if overwrite or not existing[field].strip():
                            existing[field] = val
                            changed = True
                if item.get("suppressed") is True and not existing["suppressed"]:
                    existing["suppressed"] = True
                    changed = True
                if changed:
                    existing["version"] += 1
                    counts["updated"] += 1
                    status = "updated"
                else:
                    counts["unchanged"] += 1
                    status = "unchanged"
                results.append({
                    "index": idx,
                    "external_id": ext_id,
                    "ok": True,
                    "status": status,
                    "replayed": False,
                    "id": existing["id"],
                    "version": existing["version"],
                    "contact": dict(existing),
                })
            else:
                if mode == "update_only":
                    counts["failed"] += 1
                    results.append({
                        "index": idx,
                        "external_id": ext_id,
                        "ok": False,
                        "status": "error",
                        "replayed": False,
                        "error": "Contact not found",
                    })
                    continue
                new_id = self._next_uuid("contact", lookup_email or ext_id or str(idx))
                is_missing = cd.is_missing_email(lookup_email)
                created = {
                    "id": new_id,
                    "name": item["name"],
                    "email": lookup_email,
                    "company": item.get("company", ""),
                    "notes": item.get("notes", ""),
                    "version": 1,
                    "suppressed": bool(item.get("suppressed") is True or is_missing),
                    "updated_at": "2026-06-02T12:00:00Z",
                    "topics": [],
                    "addresses": {},
                    "record_ids": [],
                }
                self.contacts[new_id] = created
                counts["created"] += 1
                results.append({
                    "index": idx,
                    "external_id": ext_id,
                    "ok": True,
                    "status": "created",
                    "replayed": False,
                    "id": new_id,
                    "version": 1,
                    "contact": dict(created),
                })

        out = {
            "request_id": request_id,
            "mode": mode,
            "summary": {"total": len(items), **counts},
            "results": results,
        }
        self.idempotency[idem_key] = json.loads(json.dumps(out))
        return self._tool_ok(req_id, out)

    def _handle_company_bulk_upsert(self, req_id, args: dict) -> dict:
        if self.connection_read_only or not self.can_write or not self.subscription_active:
            return self._tool_error(req_id, "Write access denied")
        request_id = args.get("request_id")
        items = args.get("items") or []
        if not request_id or not items or len(items) > 100:
            return self._tool_error(req_id, "Invalid request_id or items")

        idem_key = ("company_bulk_upsert", request_id)
        if idem_key in self.idempotency:
            saved = json.loads(json.dumps(self.idempotency[idem_key]))
            replayed_count = 0
            for r in saved["results"]:
                if r.get("ok"):
                    r["replayed"] = True
                    replayed_count += 1
            saved["summary"]["replayed"] = replayed_count
            return self._tool_ok(req_id, saved)

        mode = args.get("mode", "upsert")
        merge_properties = bool(args.get("merge_properties", True))
        merge_contacts = bool(args.get("merge_contacts", True))

        results = []
        counts = {"created": 0, "updated": 0, "unchanged": 0, "replayed": 0, "failed": 0}
        for idx, item in enumerate(items):
            unknown = set(item.keys()) - COMPANY_ITEM_ALLOWED
            if unknown:
                return self._tool_error(req_id, f"Unknown argument in company item: {sorted(unknown)}")
            ext_id = item.get("external_id")
            explicit_id = item.get("id")
            domain = (item.get("domain") or "").strip().lower() or None
            title = (item.get("title") or "").strip() or None

            prop_patch = {}
            for k in ("domain", "website", "industry", "size", "location"):
                if (item.get(k) or "").strip():
                    prop_patch[k] = item[k].strip()
            reserved_err = None
            for attr in item.get("attributes") or []:
                if attr["key"] in cd.RESERVED_COMPANY_ATTRIBUTES:
                    reserved_err = "Reserved company attribute"
                    break
                if attr["value"].strip():
                    prop_patch[attr["key"]] = attr["value"].strip()
            if reserved_err:
                counts["failed"] += 1
                results.append({
                    "index": idx,
                    "external_id": ext_id,
                    "ok": False,
                    "status": "error",
                    "replayed": False,
                    "error": reserved_err,
                })
                continue

            existing = None
            if explicit_id:
                existing = self.companies.get(explicit_id)
            elif domain:
                for comp in self.companies.values():
                    if comp["properties"].get("domain", "").lower() == domain:
                        existing = comp
                        break
            if existing is None and not explicit_id and title:
                for comp in self.companies.values():
                    if comp["title"].strip().lower() == title.lower():
                        existing = comp
                        break

            if existing is not None:
                if mode == "create_only":
                    counts["failed"] += 1
                    results.append({
                        "index": idx,
                        "external_id": ext_id,
                        "ok": False,
                        "status": "error",
                        "replayed": False,
                        "error": "Company already exists",
                    })
                    continue
                changed = False
                for field in ("title", "stage", "notes"):
                    val = (item.get(field) or "").strip()
                    if val and val != existing[field]:
                        existing[field] = val
                        changed = True
                if "parent_id" in item and item["parent_id"] != existing["parent_id"]:
                    existing["parent_id"] = item["parent_id"]
                    changed = True
                if prop_patch:
                    next_props = dict(existing["properties"]) if merge_properties else {}
                    next_props.update(prop_patch)
                    if next_props != existing["properties"]:
                        existing["properties"] = next_props
                        changed = True
                if "contact_ids" in item:
                    incoming = [self.aliases.get(c, c) for c in item["contact_ids"]]
                    if merge_contacts:
                        next_cids = sorted(set(existing["contact_ids"]) | set(incoming))
                    else:
                        next_cids = sorted(set(incoming))
                    if next_cids != sorted(existing["contact_ids"]):
                        existing["contact_ids"] = next_cids
                        changed = True
                if changed:
                    existing["version"] += 1
                    counts["updated"] += 1
                    status = "updated"
                else:
                    counts["unchanged"] += 1
                    status = "unchanged"
                results.append({
                    "index": idx,
                    "external_id": ext_id,
                    "ok": True,
                    "status": status,
                    "replayed": False,
                    "id": existing["id"],
                    "version": existing["version"],
                    "company": json.loads(json.dumps(existing)),
                })
            else:
                if mode == "update_only":
                    counts["failed"] += 1
                    results.append({
                        "index": idx,
                        "external_id": ext_id,
                        "ok": False,
                        "status": "error",
                        "replayed": False,
                        "error": "Company not found",
                    })
                    continue
                new_id = self._next_uuid("company", domain or title or str(idx))
                cids = sorted({self.aliases.get(c, c) for c in item.get("contact_ids") or []})
                created = {
                    "id": new_id,
                    "kind": "company",
                    "title": title,
                    "stage": (item.get("stage") or "").strip(),
                    "notes": (item.get("notes") or "").strip(),
                    "parent_id": item.get("parent_id"),
                    "properties": prop_patch,
                    "version": 1,
                    "created_at": "2026-06-02T12:00:00Z",
                    "updated_at": "2026-06-02T12:00:00Z",
                    "contact_ids": cids,
                    "child_count": 0,
                }
                self.companies[new_id] = created
                counts["created"] += 1
                results.append({
                    "index": idx,
                    "external_id": ext_id,
                    "ok": True,
                    "status": "created",
                    "replayed": False,
                    "id": new_id,
                    "version": 1,
                    "company": json.loads(json.dumps(created)),
                })

        out = {
            "request_id": request_id,
            "mode": mode,
            "summary": {"total": len(items), **counts},
            "results": results,
        }
        self.idempotency[idem_key] = json.loads(json.dumps(out))
        return self._tool_ok(req_id, out)


@contextlib.contextmanager
def start_mock_mcp_server(state: MockHarksomeMcpState):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):  # noqa: A002
            return

        def do_POST(self):
            if self.path != "/mcp":
                self.send_response(404)
                self.end_headers()
                return
            if state.redirect_next:
                state.redirect_next = False
                self.send_response(307)
                self.send_header("Location", "https://redirect.example.invalid/mcp")
                self.end_headers()
                return
            auth = self.headers.get("Authorization", "")
            if auth != f"Bearer {state.token}":
                self.send_response(401)
                self.end_headers()
                return
            if self.headers.get("MCP-Protocol-Version") != cd.MCP_PROTOCOL_VERSION:
                self.send_response(400)
                self.end_headers()
                return
            length = int(self.headers.get("Content-Length", "0"))
            state.max_body_bytes_seen = max(state.max_body_bytes_seen, length)
            if length > cd.MAX_MCP_REQUEST_BYTES:
                self.send_response(413)
                self.end_headers()
                return
            raw = self.rfile.read(length)
            if state.transient_503_remaining > 0:
                state.transient_503_remaining -= 1
                self.send_response(503)
                self.send_header("Retry-After", "0")
                self.end_headers()
                return
            msg = json.loads(raw.decode("utf-8"))
            if (
                msg.get("method") == "tools/call"
                and (msg.get("params") or {}).get("name") in ("contact_bulk_upsert", "company_bulk_upsert")
            ):
                if state.on_upsert_request is not None:
                    state.on_upsert_request(state.upsert_attempts, msg)
                if state.fail_upsert_after is not None and state.upsert_attempts >= state.fail_upsert_after:
                    state.upsert_attempts += 1
                    self.send_response(state.fail_upsert_status)
                    if state.fail_upsert_status == 503:
                        self.send_header("Retry-After", "0")
                    self.end_headers()
                    return
                state.upsert_attempts += 1
            resp = state.handle_jsonrpc(msg)
            if state.use_sse:
                body = f"event: message\ndata: {json.dumps(resp)}\n\n".encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
            else:
                body = json.dumps(resp).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{port}/mcp"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)


def write_fixture(directory: Path, name: str, text: str, *, bom: bool = False) -> Path:
    path = directory / name
    encoding = "utf-8-sig" if bom else "utf-8"
    path.write_text(text, encoding=encoding)
    return path


class DestinationAndSecretHygieneTest(unittest.TestCase):
    def test_destination_validation(self):
        self.assertEqual(cd.parse_destination_url("harksome.example.invalid"), "https://harksome.example.invalid/mcp")
        self.assertEqual(cd.parse_destination_url("https://harksome.example.invalid"), "https://harksome.example.invalid/mcp")
        self.assertEqual(cd.parse_destination_url("https://harksome.example.invalid/mcp"), "https://harksome.example.invalid/mcp")
        self.assertEqual(cd.parse_destination_url("http://127.0.0.1:4317"), "http://127.0.0.1:4317/mcp")
        self.assertEqual(cd.parse_destination_url("http://127.0.0.1:4317/mcp"), "http://127.0.0.1:4317/mcp")

        bad_destinations = [
            "",
            "http://harksome.example.invalid/mcp",
            "https://user:pass@harksome.example.invalid/mcp",
            "https://harksome.example.invalid:8443/mcp",
            "https://harksome.example.invalid/other",
            "https://harksome.example.invalid/mcp?token=abc",
            "https://harksome.example.invalid/mcp#frag",
            "http://127.0.0.1/mcp",
            "http://192.168.1.10:4317/mcp",
            "ftp://harksome.example.invalid/mcp",
            "localhost",
        ]
        for bad in bad_destinations:
            with self.assertRaises(cd.PolicyError, msg=f"Should reject {bad!r}"):
                cd.parse_destination_url(bad)

    def test_credentials_rejected_in_cli_args_and_token_env(self):
        with self.assertRaises(cd.PolicyError):
            cd.check_cli_arguments_for_secrets(["import", "--token", "secret-val"])
        with self.assertRaises(cd.PolicyError):
            cd.check_cli_arguments_for_secrets(["import", "--api-key=secret-val"])
        with self.assertRaises(cd.PolicyError):
            cd.check_cli_arguments_for_secrets(["import", "--source", "Bearer abcdefgh1234"])
        with self.assertRaises(cd.PolicyError):
            cd.check_cli_arguments_for_secrets(
                ["import", "--source", FICTIONAL_TOKEN],
                secrets=[FICTIONAL_TOKEN],
            )
        with self.assertRaises(cd.PolicyError):
            cd.validate_token_env_name("harksome-raw-secret-token")

        # Main refuses secret passed via CLI and never echoes token in stderr.
        stderr = io.StringIO()
        with (
            patch.dict(os.environ, {"COMET_AGENT": FICTIONAL_TOKEN}, clear=True),
            contextlib.redirect_stderr(stderr),
        ):
            rc = cd.main(["preflight", "--source", FICTIONAL_TOKEN])
        self.assertEqual(rc, 2)
        self.assertNotIn(FICTIONAL_TOKEN, stderr.getvalue())


class OfflinePreflightMappingAndConsentTest(unittest.TestCase):
    def test_hubspot_and_twenty_common_headers_and_consent_protection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # HubSpot-style UTF-8 BOM contacts fixture + marketing consent & opt-out columns + missing email
            contacts_csv = write_fixture(
                root,
                "hubspot_contacts.csv",
                (
                    "hs_object_id,First Name,Last Name,Email Address,Company Name,Marketing contact status,"
                    "Unsubscribed from all email,Job Title,Phone Number\n"
                    "HS-101,Nora,Fictional,NORA@ORION.EXAMPLE,Orion Robotics,Opted In,false,VP Ops,+1-555-0101\n"
                    "HS-102,Owen,Optout,owen@orion.example,Orion Robotics,Subscribed,true,Engineer,\n"
                    "HS-103,Priya,Revoked,priya@gmail.com,Orion Robotics,Unsubscribed,false,Advisor,\n"
                    "HS-104,Quinn,NoEmail,,Orion Robotics,Opted In,false,Founder,\n"
                    "HS-101,Nora,Fictional,nora@orion.example,Orion Robotics,Opted In,false,VP Ops,+1-555-0101\n"
                ),
                bom=True,
            )
            companies_csv = write_fixture(
                root,
                "hubspot_companies.csv",
                (
                    "hs_object_id,Account Name,Website,Industry,NumberOfEmployees,City,Country,Lifecycle Stage\n"
                    "CO-1,Orion Robotics,https://www.orion.example/about,Robotics,45,Austin,USA,qualified\n"
                ),
            )

            report = cd.build_import_report(
                contacts_path=contacts_csv,
                companies_path=companies_csv,
                source="twenty_crm",
                append_extra_to_notes=True,
            )

            self.assertEqual(report["mode"], "offline_preview")
            self.assertFalse(report["writes_performed"])
            self.assertIsNone(report["workspace"])
            self.assertEqual(report["preflight"]["blocking_error_count"], 0)

            c_sum = report["preflight"]["contacts"]["summary"]
            self.assertEqual(c_sum["input_rows"], 5)
            self.assertEqual(c_sum["exact_duplicates_collapsed"], 1)
            self.assertEqual(c_sum["valid_rows"], 4)
            self.assertEqual(c_sum["missing_email_rows"], 1)
            # Marketing consent opted-in rows (Nora, Owen, Quinn) were ignored, NEVER opted-in;
            # Priya's "Unsubscribed" in marketing consent column enforced protective suppression.
            self.assertEqual(c_sum["marketing_consent_ignored_rows"], 3)
            self.assertEqual(c_sum["marketing_consent_optout_enforced_rows"], 1)

            plans = {p["external_id"]: p for p in report["reconciliation"]["contacts"]["plans"]}
            # Nora: normalized lowercase email, composed full name, notes enriched, NOT suppressed, NO consent field.
            self.assertEqual(plans["HS-101"]["item"]["name"], "Nora Fictional")
            self.assertEqual(plans["HS-101"]["item"]["email"], "nora@orion.example")
            self.assertNotIn("suppressed", plans["HS-101"]["item"])
            self.assertIn("Job title: VP Ops", plans["HS-101"]["item"]["notes"])
            self.assertIn("Phone: +1-555-0101", plans["HS-101"]["item"]["notes"])

            # Owen: explicit Unsubscribed=true -> suppressed=True even though Marketing status was Subscribed!
            self.assertTrue(plans["HS-102"]["item"]["suppressed"])

            # Priya: gmail.com skipped for domain matching, matched by company name; consent=Unsubscribed -> suppressed=True.
            self.assertTrue(plans["HS-103"]["item"]["suppressed"])
            self.assertEqual(report["reconciliation"]["cross_links"]["free_email_domains_skipped"], 1)

            # Quinn: missing email derives exact Rust-compatible @no-email.invalid placeholder without forcing explicit opt-out flag.
            expected_placeholder = cd.derive_missing_email_placeholder("twenty_crm", "HS-104")
            self.assertTrue(expected_placeholder.endswith("@no-email.invalid"))
            self.assertEqual(plans["HS-104"]["email"], expected_placeholder)
            self.assertTrue(plans["HS-104"]["missing_email"])
            self.assertNotIn("email", plans["HS-104"]["item"])
            self.assertNotIn("suppressed", plans["HS-104"]["item"])

            # Company normalized domain from website URL and composed city+country location.
            co_plan = report["reconciliation"]["companies"]["plans"][0]
            self.assertEqual(co_plan["item"]["domain"], "orion.example")
            self.assertEqual(co_plan["item"]["website"], "https://www.orion.example/about")
            self.assertEqual(co_plan["item"]["location"], "Austin, USA")
            self.assertEqual(report["reconciliation"]["cross_links"]["matched_count"], 4)

            # Reversible dry-run report contains planned creations and explicit operator limitations.
            self.assertEqual(len(report["reversal"]["created_contacts"]), 4)
            self.assertEqual(len(report["reversal"]["created_companies"]), 1)
            self.assertTrue(any("operator-assisted" in x for x in report["reversal"]["limitations"]))

    def test_custom_mapping_non_uuid_id_and_validation_errors(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            mapping_file = write_fixture(
                root,
                "map.json",
                json.dumps({
                    "contacts": {"Person Label": "name", "Mail": "email", "OptOutFlag": "suppressed"},
                    "companies": {"Org Label": "title", "Web Domain": "domain"},
                }),
            )
            contacts_csv = write_fixture(
                root,
                "custom_contacts.csv",
                (
                    "id,Person Label,Mail,OptOutFlag\n"
                    "1001,Mina Valid,mina@cobalt.example,false\n"
                    "1002,Bad Email,not-an-email,false\n"
                    "1003,Ambiguous DNC,amb@cobalt.example,maybe\n"
                    "1001,Mina Conflict,mina@cobalt.example,false\n"
                    ",Missing Identity,,false\n"
                ),
            )
            companies_csv = write_fixture(
                root,
                "custom_companies.csv",
                (
                    "id,Org Label,Web Domain,attributes_json\n"
                    "C-1,Cobalt Works,https://cobalt.example/home,\"{\"\"tier\"\":\"\"gold\"\"}\"\n"
                    "C-2,Bad Reserved,reserved.example,\"{\"\"twenty_id\"\":\"\"bad\"\"}\"\n"
                ),
            )

            report = cd.build_import_report(
                contacts_path=contacts_csv,
                companies_path=companies_csv,
                mapping_path=mapping_file,
            )
            # Non-UUID `id` column auto-detected as external_id.
            self.assertEqual(report["preflight"]["contacts"]["mapping"]["mapped"]["id"], "external_id")
            self.assertEqual(report["preflight"]["companies"]["mapping"]["mapped"]["id"], "external_id")
            # Blocking errors caught offline: bad email, ambiguous suppression, duplicate conflict, missing identity, reserved attr.
            self.assertEqual(report["preflight"]["contacts"]["summary"]["error_rows"], 4)
            self.assertEqual(report["preflight"]["companies"]["summary"]["error_rows"], 1)
            self.assertEqual(report["preflight"]["blocking_error_count"], 5)

    def test_duplicate_csv_header_fails_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad_csv = write_fixture(Path(tmp), "dup.csv", "Email,Name,email\na@b.example,Ada,x@b.example\n")
            with self.assertRaises(cd.ValidationError):
                cd.preflight_contacts_csv(bad_csv)

    def test_apply_requires_explicit_destination_and_workspace_id(self):
        with tempfile.TemporaryDirectory() as tmp:
            c_csv = write_fixture(Path(tmp), "c.csv", "name,email\nAda,ada@example.invalid\n")
            with patch.dict(os.environ, {"COMET_HOST": "ambient.example.invalid", "COMET_AGENT": FICTIONAL_TOKEN}, clear=True):
                with self.assertRaises(cd.PolicyError):
                    cd.build_import_report(contacts_path=c_csv, apply=True, workspace_id=WORKSPACE_A)
                with self.assertRaises(cd.PolicyError):
                    cd.build_import_report(contacts_path=c_csv, apply=True, destination="https://ambient.example.invalid/mcp")


class BoundedChunkingAndSizeLimitTest(unittest.TestCase):
    def test_chunking_enforces_both_item_count_and_128kib_body_limit(self):
        # 15 contacts each with ~9,500-byte notes -> ~142 KiB total > 131,072 bytes!
        # Must split into at least 2 chunks even though batch_size=100!
        big_note = "A" * 9_500
        items = [
            {"name": f"Person {i}", "email": f"person{i}@chunk.example", "notes": big_note}
            for i in range(15)
        ]
        batches = cd.chunk_bulk_operations(
            "contact_bulk_upsert",
            items,
            base_args={"mode": "upsert", "source": "csv_import", "overwrite_fields": False, "allow_alias_updates": False},
            workspace_id=WORKSPACE_A,
            batch_size=100,
        )
        self.assertGreaterEqual(len(batches), 2)
        self.assertEqual(sum(b["item_count"] for b in batches), 15)
        for batch in batches:
            self.assertLessEqual(batch["item_count"], cd.MAX_BULK_ITEMS)
            self.assertLessEqual(batch["request_bytes"], cd.SAFE_MCP_BATCH_BYTES)
            self.assertLessEqual(batch["request_bytes"], cd.MAX_MCP_REQUEST_BYTES)
            self.assertLessEqual(len(batch["request_id"]), cd.MAX_REQUEST_ID_BYTES)

        # Deterministic request_id for identical inputs; different request_id when content changes.
        batches_again = cd.chunk_bulk_operations(
            "contact_bulk_upsert",
            items,
            base_args={"mode": "upsert", "source": "csv_import", "overwrite_fields": False, "allow_alias_updates": False},
            workspace_id=WORKSPACE_A,
            batch_size=100,
        )
        self.assertEqual([b["request_id"] for b in batches], [b["request_id"] for b in batches_again])
        items_modified = [dict(items[0], name="Person 0 Edited"), *items[1:]]
        batches_mod = cd.chunk_bulk_operations(
            "contact_bulk_upsert",
            items_modified,
            base_args={"mode": "upsert", "source": "csv_import", "overwrite_fields": False, "allow_alias_updates": False},
            workspace_id=WORKSPACE_A,
            batch_size=100,
        )
        self.assertNotEqual(batches[0]["request_id"], batches_mod[0]["request_id"])


class LiveMcpWorkflowRoundtripAndRevertTest(unittest.TestCase):
    def test_workspace_identity_and_tool_support_gates(self):
        state = MockHarksomeMcpState()
        state.seed_default_workspace()
        with start_mock_mcp_server(state) as url:
            client = cd.McpClient(url, token=FICTIONAL_TOKEN, sleep=lambda _: None)

            # 1. Missing tool in tools/list -> PolicyError before any write.
            state.disabled_tools.add("contact_bulk_upsert")
            with self.assertRaises(cd.PolicyError):
                client.verify_workspace_and_tools(
                    workspace_id=WORKSPACE_A,
                    required_tools=["contact_bulk_upsert"],
                    require_write=True,
                )
            state.disabled_tools.clear()

            # 2. Missing tool in capabilities catalog (read-only OAuth scope) -> PolicyError.
            state.connection_read_only = True
            with self.assertRaises(cd.PolicyError):
                client.verify_workspace_and_tools(
                    workspace_id=WORKSPACE_A,
                    required_tools=["contact_bulk_upsert"],
                    require_write=True,
                )
            state.connection_read_only = False

            # 3. Inactive subscription -> PolicyError for write.
            state.subscription_active = False
            with self.assertRaises(cd.PolicyError):
                client.verify_workspace_and_tools(
                    workspace_id=WORKSPACE_A,
                    required_tools=["contact_bulk_upsert"],
                    require_write=True,
                )
            state.subscription_active = True

            # 4. Human token / disabled agent / hosted_model / mismatched workspace or agent -> refused.
            state.human = True
            with self.assertRaises(cd.PolicyError):
                client.verify_workspace_and_tools(workspace_id=WORKSPACE_A, required_tools=["contact_export"])
            state.human = False

            state.hosted_model = True
            with self.assertRaises(cd.PolicyError):
                client.verify_workspace_and_tools(workspace_id=WORKSPACE_A, required_tools=["contact_export"])
            state.hosted_model = False

            with self.assertRaises(cd.PolicyError):
                client.verify_workspace_and_tools(workspace_id=WORKSPACE_B, required_tools=["contact_export"])
            with self.assertRaises(cd.PolicyError):
                client.verify_workspace_and_tools(
                    workspace_id=WORKSPACE_A,
                    required_tools=["contact_export"],
                    expect_agent=AGENT_B,
                )
            with self.assertRaises(cd.PolicyError):
                client.verify_workspace_and_tools(
                    workspace_id=WORKSPACE_A,
                    required_tools=["contact_export"],
                    expect_workspace_name="Wrong Workspace",
                )

            # 5. Restricted-live workspace requires explicit --allow-restricted-live for writes.
            state.external_delivery = True
            state.transport = "restricted"
            with self.assertRaises(cd.PolicyError):
                client.verify_workspace_and_tools(
                    workspace_id=WORKSPACE_A,
                    required_tools=["contact_bulk_upsert"],
                    require_write=True,
                    allow_restricted_live=False,
                )
            ok = client.verify_workspace_and_tools(
                workspace_id=WORKSPACE_A,
                required_tools=["contact_bulk_upsert"],
                require_write=True,
                allow_restricted_live=True,
            )
            self.assertEqual(ok["transport"], "restricted")
            state.external_delivery = False
            state.transport = "simulation"

            # 6. HTTP redirect refused.
            state.redirect_next = True
            with self.assertRaises(cd.PolicyError):
                client.list_tools()

            # 7. SSE response & transient 503 retry succeed cleanly.
            state.use_sse = True
            state.transient_503_remaining = 1
            verified = client.verify_workspace_and_tools(
                workspace_id=WORKSPACE_A,
                required_tools=["contact_export", "company_export"],
                require_write=False,
                expect_agent=AGENT_A,
                expect_workspace_name="Northwind Fictional Studio",
            )
            self.assertEqual(verified["workspace_id"], WORKSPACE_A)
            self.assertEqual(verified["workspace_name"], "Northwind Fictional Studio")

    def test_end_to_end_live_dry_run_apply_export_roundtrip_and_revert(self):
        state = MockHarksomeMcpState()
        state.seed_default_workspace()
        with start_mock_mcp_server(state) as url, tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            contacts_csv = write_fixture(
                root,
                "import_contacts.csv",
                (
                    "external_id,First Name,Last Name,Email,Company,Notes,suppressed,marketing_consent\n"
                    "EXT-1,Ada,Fictional Updated,ada@northwind.example,Northwind Labs,Refreshed note,false,yes\n"
                    "EXT-2,Bram,Optout,bram@northwind.example,Northwind Labs,Try unsuppress,false,yes\n"
                    "EXT-3,Clara,OldAlias,clara.old@solstice.example,Solstice Systems,Alias row,false,no\n"
                    "EXT-4,Dina,Newcomer,dina@meridian.example,Meridian Craft,New lead,false,true\n"
                    "EXT-5,Eli,NoMail,,Meridian Craft,Phone-only lead,false,true\n"
                ),
            )
            companies_csv = write_fixture(
                root,
                "import_companies.csv",
                (
                    "external_id,Company Name,Domain,Website,Industry,Stage,Notes\n"
                    "CO-NW,Northwind Labs,northwind.example,https://northwind.example,Enterprise Software,expansion,Updated account note\n"
                    "CO-SOL,Solstice Systems,solstice.example,,Global Logistics,active,Refreshed Solstice note\n"
                    "CO-MER,Meridian Craft,meridian.example,https://meridian.example,Design,prospect,New studio\n"
                ),
            )

            env = {"COMET_AGENT": FICTIONAL_TOKEN}

            # 1. Read-only live dry-run reconciliation performs ZERO writes!
            dry_report = cd.build_import_report(
                contacts_path=contacts_csv,
                companies_path=companies_csv,
                overwrite_fields=True,
                reconcile_live=True,
                apply=False,
                destination=url,
                workspace_id=WORKSPACE_A,
                environ=env,
            )
            self.assertEqual(dry_report["mode"], "live_dry_run")
            self.assertFalse(dry_report["writes_performed"])
            write_calls = [
                c for c in state.calls
                if c["method"] == "tools/call"
                and c["params"]["name"] in ("contact_bulk_upsert", "company_bulk_upsert", "subscription_set")
            ]
            self.assertEqual(write_calls, [])

            c_actions = dry_report["reconciliation"]["contacts"]["action_counts"]
            self.assertEqual(c_actions.get("update"), 2)  # Ada + Bram (notes update, still suppressed!)
            self.assertEqual(c_actions.get("alias_conflict"), 1)  # Clara alias untouched!
            self.assertEqual(c_actions.get("create"), 2)  # Dina + Eli (missing-email placeholder)

            # 2. Apply via CLI main() to also verify stdout/report secret hygiene & 0600 permissions.
            report_path = root / "apply_report.json"
            stdout = io.StringIO()
            stderr = io.StringIO()
            with (
                patch.dict(os.environ, env, clear=True),
                contextlib.redirect_stdout(stdout),
                contextlib.redirect_stderr(stderr),
            ):
                rc = cd.main([
                    "import",
                    "--contacts", str(contacts_csv),
                    "--companies", str(companies_csv),
                    "--overwrite-fields",
                    "--apply",
                    "--destination", url,
                    "--workspace-id", WORKSPACE_A,
                    "--expect-agent", AGENT_A,
                    "--report", str(report_path),
                ])
            self.assertEqual(rc, 0, stderr.getvalue())
            self.assertNotIn(FICTIONAL_TOKEN, stdout.getvalue())
            self.assertNotIn(FICTIONAL_TOKEN, stderr.getvalue())
            report_text = report_path.read_text(encoding="utf-8")
            self.assertNotIn(FICTIONAL_TOKEN, report_text)
            self.assertEqual(stat.S_IMODE(report_path.stat().st_mode), 0o600)

            applied = json.loads(report_text)
            self.assertEqual(applied["mode"], "applied")
            self.assertTrue(applied["writes_performed"])
            self.assertEqual(applied["execution"]["contacts_summary"]["created"], 2)
            self.assertEqual(applied["execution"]["contacts_summary"]["updated"], 2)
            self.assertEqual(applied["execution"]["companies_summary"]["created"], 1)
            self.assertEqual(applied["execution"]["companies_summary"]["updated"], 2)

            # Verify Bram stayed suppressed (never cleared!), Clara alias left canonical untouched,
            # Eli created suppressed with @no-email.invalid placeholder, Dina linked onto Meridian Craft,
            # and NO subscription_set or outreach tool was ever called.
            self.assertTrue(state.contacts[CONTACT_SUPPRESSED]["suppressed"])
            self.assertEqual(state.contacts[CONTACT_CANONICAL]["name"], "Clara Canonical")
            dina = next(c for c in state.contacts.values() if c["email"] == "dina@meridian.example")
            eli = next(c for c in state.contacts.values() if c["email"].endswith("@no-email.invalid"))
            self.assertTrue(eli["suppressed"])
            meridian = next(co for co in state.companies.values() if co["title"] == "Meridian Craft")
            self.assertIn(dina["id"], meridian["contact_ids"])
            self.assertIn(eli["id"], meridian["contact_ids"])
            # Solstice Systems preserved reserved twenty_id while updating industry!
            self.assertEqual(state.companies[COMPANY_TWENTY]["properties"]["twenty_id"], "tw-co-9001")
            self.assertEqual(state.companies[COMPANY_TWENTY]["properties"]["industry"], "Global Logistics")
            called_tools = {c["params"]["name"] for c in state.calls if c["method"] == "tools/call"}
            self.assertNotIn("subscription_set", called_tools)
            self.assertLessEqual(state.max_body_bytes_seen, cd.MAX_MCP_REQUEST_BYTES)

            # 3. Paginated export (--page-size 2 forces multi-page cursor pagination) + roundtrip!
            exported_contacts_csv = root / "export_contacts.csv"
            exported_companies_csv = root / "export_companies.csv"
            exported_json = root / "export_archive.json"
            with (
                patch.dict(os.environ, env, clear=True),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(stderr),
            ):
                rc_exp = cd.main([
                    "export",
                    "--destination", url,
                    "--workspace-id", WORKSPACE_A,
                    "--page-size", "2",
                    "--include-aliases",
                    "--contacts-out", str(exported_contacts_csv),
                    "--companies-out", str(exported_companies_csv),
                    "--json-out", str(exported_json),
                ])
            self.assertEqual(rc_exp, 0, stderr.getvalue())
            self.assertNotIn(FICTIONAL_TOKEN, exported_contacts_csv.read_text(encoding="utf-8"))
            self.assertNotIn(FICTIONAL_TOKEN, exported_companies_csv.read_text(encoding="utf-8"))
            self.assertNotIn(FICTIONAL_TOKEN, exported_json.read_text(encoding="utf-8"))
            exp_archive = json.loads(exported_json.read_text(encoding="utf-8"))
            self.assertGreaterEqual(exp_archive["counts"]["contact_pages"], 3)
            self.assertGreaterEqual(exp_archive["counts"]["company_pages"], 2)
            self.assertEqual(exp_archive["counts"]["contacts"], 6)
            self.assertEqual(exp_archive["counts"]["companies"], 3)

            # Verify exported CSV preserves reserved twenty_id outside attributes_json.
            with exported_companies_csv.open(encoding="utf-8") as fh:
                comp_rows = list(csv.DictReader(fh))
            sol_row = next(r for r in comp_rows if r["id"] == COMPANY_TWENTY)
            self.assertIn("twenty_id", sol_row["source_metadata_json"])
            self.assertEqual(sol_row["attributes_json"], "")

            # Roundtrip the exported CSVs straight back into live reconciliation:
            # 0 errors, merged alias skipped cleanly, all canonical contacts & companies unchanged,
            # and Ada's exported topic "product-updates" is ignored for consent writes!
            roundtrip = cd.build_import_report(
                contacts_path=exported_contacts_csv,
                companies_path=exported_companies_csv,
                reconcile_live=True,
                apply=False,
                destination=url,
                workspace_id=WORKSPACE_A,
                environ=env,
            )
            self.assertEqual(roundtrip["preflight"]["blocking_error_count"], 0)
            self.assertEqual(roundtrip["preflight"]["contacts"]["summary"]["marketing_consent_ignored_rows"], 1)
            self.assertEqual(roundtrip["reconciliation"]["contacts"]["action_counts"], {"unchanged": 5})
            self.assertEqual(roundtrip["reconciliation"]["companies"]["action_counts"], {"unchanged": 3})
            self.assertEqual(roundtrip["batches"]["contacts"], [])
            self.assertEqual(roundtrip["batches"]["companies"], [])

            # 4. Reversible rollback (`revert`): offline preview first (no writes), cross-workspace refused,
            # then --apply --suppress-created --archive-created-companies restores exact before-state!
            calls_before_revert = len(state.calls)
            rev_preview = cd.run_revert(report_path=report_path, apply=False, suppress_created=True)
            self.assertEqual(rev_preview["mode"], "offline_preview")
            self.assertFalse(rev_preview["writes_performed"])
            self.assertEqual(len(state.calls), calls_before_revert)

            with self.assertRaises(cd.PolicyError):
                cd.run_revert(
                    report_path=report_path,
                    apply=True,
                    destination=url,
                    workspace_id=WORKSPACE_B,
                    environ=env,
                )

            rev_applied = cd.run_revert(
                report_path=report_path,
                apply=True,
                destination=url,
                workspace_id=WORKSPACE_A,
                suppress_created=True,
                archive_created_companies=True,
                environ=env,
            )
            self.assertEqual(rev_applied["mode"], "applied")
            self.assertTrue(rev_applied["writes_performed"])

            # Ada restored to pre-import name & notes; Northwind Labs & Solstice Systems restored
            # (with Solstice keeping twenty_id!); Dina suppressed; Meridian Craft archived & unlinked.
            self.assertEqual(state.contacts[CONTACT_EXISTING]["name"], "Ada Fictional")
            self.assertEqual(state.contacts[CONTACT_EXISTING]["notes"], "Initial onboarding note")
            self.assertTrue(state.contacts[dina["id"]]["suppressed"])
            self.assertEqual(state.companies[COMPANY_EXISTING]["stage"], "customer")
            self.assertEqual(state.companies[COMPANY_EXISTING]["properties"]["industry"], "Software")
            self.assertEqual(state.companies[COMPANY_TWENTY]["properties"]["industry"], "Logistics")
            self.assertEqual(state.companies[COMPANY_TWENTY]["properties"]["twenty_id"], "tw-co-9001")
            self.assertEqual(state.companies[meridian["id"]]["stage"], "archived")
            self.assertEqual(state.companies[meridian["id"]]["contact_ids"], [])

    def test_export_pagination_fails_closed_on_stalled_cursor_or_max_pages(self):
        state = MockHarksomeMcpState()
        state.seed_default_workspace()
        with start_mock_mcp_server(state) as url:
            client = cd.McpClient(url, token=FICTIONAL_TOKEN, sleep=lambda _: None)

            # Max pages ceiling prevents silent truncation.
            with self.assertRaises(cd.PolicyError):
                client.export_contacts(workspace_id=WORKSPACE_A, page_size=1, max_pages=1)

            # Non-advancing cursor fails closed instead of looping forever.
            state.break_export_cursor = True
            with self.assertRaises(cd.PolicyError):
                client.export_contacts(workspace_id=WORKSPACE_A, page_size=1, max_pages=10)

    def test_custom_token_env_and_check_workspace_cli(self):
        state = MockHarksomeMcpState()
        state.token = FICTIONAL_CUSTOM_TOKEN
        state.seed_default_workspace()
        with start_mock_mcp_server(state) as url:
            stdout = io.StringIO()
            stderr = io.StringIO()
            with (
                patch.dict(os.environ, {"CUSTOM_HARKSOME_TOKEN": FICTIONAL_CUSTOM_TOKEN}, clear=True),
                contextlib.redirect_stdout(stdout),
                contextlib.redirect_stderr(stderr),
            ):
                rc = cd.main([
                    "check-workspace",
                    "--destination", url,
                    "--workspace-id", WORKSPACE_A,
                    "--require-write",
                    "--token-env", "CUSTOM_HARKSOME_TOKEN",
                    "--format", "json",
                ])
            self.assertEqual(rc, 0, stderr.getvalue())
            out = stdout.getvalue()
            self.assertNotIn(FICTIONAL_CUSTOM_TOKEN, out)
            parsed = json.loads(out)
            self.assertEqual(parsed["workspace_id"], WORKSPACE_A)
            self.assertTrue(parsed["can_write"])
            self.assertIn("contact_bulk_upsert", parsed["verified_tools"])
            self.assertIn("company_export", parsed["verified_tools"])

    def test_salesforce_pipedrive_headers_and_cli_offline_default_needs_no_token(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sf_contacts = write_fixture(
                root,
                "salesforce_contacts.csv",
                (
                    "Salesforce ID,Full Name,Primary Email,Organization Name,Has Opted Out Of Email,Email Opt In\n"
                    "003XX0000001,Sora Fictional,sora@helios.example,Helios Bio,false,true\n"
                    "003XX0000002,Taro Fictional,taro@helios.example,Helios Bio,true,true\n"
                ),
            )
            sf_companies = write_fixture(
                root,
                "salesforce_accounts.csv",
                (
                    "Account ID,Account Name,Website,Industry,NumberOfEmployees,Billing City,Country\n"
                    "001XX0000001,Helios Bio,https://helios.example,Biotech,120,Boston,USA\n"
                ),
            )
            report_out = root / "offline_preview.json"
            stdout = io.StringIO()
            stderr = io.StringIO()
            # Run `import` WITHOUT --apply and WITHOUT any token or destination in env -> 100% offline preview.
            with (
                patch.dict(os.environ, {}, clear=True),
                contextlib.redirect_stdout(stdout),
                contextlib.redirect_stderr(stderr),
            ):
                rc = cd.main([
                    "import",
                    "--contacts", str(sf_contacts),
                    "--companies", str(sf_companies),
                    "--map-company", "Billing City=city",
                    "--report", str(report_out),
                ])
            self.assertEqual(rc, 0, stderr.getvalue())
            self.assertIn("OFFLINE PREVIEW", stdout.getvalue())
            rep = json.loads(report_out.read_text(encoding="utf-8"))
            self.assertEqual(rep["mode"], "offline_preview")
            self.assertFalse(rep["writes_performed"])
            self.assertEqual(rep["preflight"]["contacts"]["summary"]["valid_rows"], 2)
            self.assertEqual(rep["preflight"]["contacts"]["summary"]["marketing_consent_ignored_rows"], 2)
            co_item = rep["reconciliation"]["companies"]["plans"][0]["item"]
            self.assertEqual(co_item["title"], "Helios Bio")
            self.assertEqual(co_item["domain"], "helios.example")
            self.assertEqual(co_item["size"], "120")
            self.assertEqual(co_item["location"], "Boston, USA")

            # `preflight` subcommand structurally rejects --apply.
            with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as ctx:
                cd.main(["preflight", "--contacts", str(sf_contacts), "--apply"])
            self.assertNotEqual(ctx.exception.code, 0)

    def test_live_conflicts_skip_invalid_and_128kib_multi_batch_with_retry(self):
        state = MockHarksomeMcpState()
        state.seed_default_workspace()
        with start_mock_mcp_server(state) as url, tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = {"COMET_AGENT": FICTIONAL_TOKEN}

            # Email overwrite conflict (matching existing contact UUID with a different real email)
            # + valid new contact.
            conflict_csv = write_fixture(
                root,
                "conflict_contacts.csv",
                (
                    "id,name,email,company\n"
                    f"{CONTACT_EXISTING},Ada Renamed,changed@other.example,Northwind Labs\n"
                    ",Freya Valid,freya@northwind.example,Northwind Labs\n"
                ),
            )
            # Without --skip-invalid, --apply refuses BEFORE writing any rows.
            with self.assertRaises(cd.ValidationError):
                cd.build_import_report(
                    contacts_path=conflict_csv,
                    apply=True,
                    destination=url,
                    workspace_id=WORKSPACE_A,
                    environ=env,
                )
            self.assertFalse(any(c["email"] == "freya@northwind.example" for c in state.contacts.values()))

            # With --skip-invalid, valid row applies while conflicting email row is blocked and reported.
            partial = cd.build_import_report(
                contacts_path=conflict_csv,
                apply=True,
                skip_invalid=True,
                destination=url,
                workspace_id=WORKSPACE_A,
                environ=env,
            )
            self.assertEqual(partial["reconciliation"]["contacts"]["action_counts"]["email_conflict"], 1)
            self.assertEqual(partial["execution"]["contacts_summary"]["created"], 1)
            self.assertTrue(any(c["email"] == "freya@northwind.example" for c in state.contacts.values()))
            self.assertEqual(state.contacts[CONTACT_EXISTING]["email"], "ada@northwind.example")

            # Live 128 KiB chunking against mock server enforcing HTTP 413 > 131,072 bytes,
            # plus transient HTTP 503 retry during bulk upsert.
            big_note = "N" * 9_500
            lines = ["external_id,name,email,notes"]
            for i in range(15):
                lines.append(f"BIG-{i},Large Note {i},large{i}@chunked.example,{big_note}")
            big_csv = write_fixture(root, "big_contacts.csv", "\n".join(lines) + "\n")

            state.transient_503_remaining = 1
            big_report = cd.build_import_report(
                contacts_path=big_csv,
                apply=True,
                batch_size=100,
                destination=url,
                workspace_id=WORKSPACE_A,
                rpc_retries=3,
                environ=env,
            )
            self.assertGreaterEqual(len(big_report["batches"]["contacts"]), 2)
            self.assertEqual(big_report["execution"]["contacts_summary"]["created"], 15)
            self.assertEqual(big_report["execution"]["contacts_summary"]["failed"], 0)
            self.assertLessEqual(state.max_body_bytes_seen, cd.MAX_MCP_REQUEST_BYTES)

            # Auth error (401) must fail immediately without retrying.
            bad_client = cd.McpClient(url, token="wrong-fictional-token-9999", retries=3, sleep=lambda _: self.fail("must not retry 401"))
            with self.assertRaises(cd.AuthError):
                bad_client.list_tools()

    def test_company_extra_attributes_and_ambiguous_title_detection(self):
        state = MockHarksomeMcpState()
        state.seed_default_workspace()
        # Add a domainless company sharing title "Northwind Labs" alongside existing northwind.example
        # so incoming title+domain triggers exact src/batch.rs ambiguous_match protection.
        dup_title_id = "66666666-6666-4666-8666-666666666663"
        state.companies[dup_title_id] = {
            "id": dup_title_id,
            "kind": "company",
            "title": "Northwind Labs",
            "stage": "lead",
            "notes": "",
            "parent_id": None,
            "properties": {},
            "version": 1,
            "created_at": "2026-05-03T08:00:00Z",
            "updated_at": "2026-06-01T10:06:00Z",
            "contact_ids": [],
            "child_count": 0,
        }
        with start_mock_mcp_server(state) as url, tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            companies_csv = write_fixture(
                root,
                "companies_extra.csv",
                (
                    "Company Name,Domain,Segment,twenty_workspace\n"
                    "Northwind Labs,different-domain.example,Midmarket,ws-ignored\n"
                    "Solstice Systems,solstice-other.example,Growth,ws-ignored-2\n"
                    "Helios Works,helios.example,Enterprise,ws-ignored-3\n"
                ),
            )
            rep = cd.build_import_report(
                companies_path=companies_csv,
                company_extra_to_attributes=True,
                reconcile_live=True,
                apply=False,
                destination=url,
                workspace_id=WORKSPACE_A,
                environ={"COMET_AGENT": FICTIONAL_TOKEN},
            )
            plans = {p["title"]: p for p in rep["reconciliation"]["companies"]["plans"]}
            # Domainless + domain-bearing Northwind Labs -> ambiguous_match (matching src/batch.rs).
            self.assertEqual(plans["Northwind Labs"]["action"], "ambiguous_match")
            # Solstice Systems only exists with solstice.example -> solstice-other.example creates a distinct company.
            self.assertEqual(plans["Solstice Systems"]["action"], "create")
            # Helios Works maps non-reserved `Segment` into attributes and skips reserved `twenty_workspace`.
            helios_attrs = plans["Helios Works"]["item"].get("attributes") or []
            self.assertEqual(helios_attrs, [{"key": "segment", "value": "Enterprise"}])
            self.assertTrue(any("twenty_workspace" in w for w in plans["Helios Works"]["warnings"]))

            # Also verify idempotent replay when calling contact_bulk_upsert twice with the same request_id.
            client = cd.McpClient(url, token=FICTIONAL_TOKEN)
            payload = {
                "request_id": "fictional-replay-key-001",
                "mode": "upsert",
                "items": [{"name": "Idem Person", "email": "idem@helios.example"}],
            }
            first = client.call_tool("contact_bulk_upsert", payload, workspace_id=WORKSPACE_A)
            second = client.call_tool("contact_bulk_upsert", payload, workspace_id=WORKSPACE_A)
            self.assertEqual(first["summary"]["created"], 1)
            self.assertEqual(second["summary"]["replayed"], 1)
            self.assertEqual(first["results"][0]["id"], second["results"][0]["id"])


class DurablePartialRecoveryTest(unittest.TestCase):
    def test_mid_import_failure_checkpoints_before_writes_and_flags_ambiguous_batch(self):
        state = MockHarksomeMcpState()
        state.seed_default_workspace()
        with start_mock_mcp_server(state) as url, tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            contacts_csv = write_fixture(
                root,
                "multi_batch_contacts.csv",
                (
                    "external_id,name,email,company,notes\n"
                    "B0-1,Ada Updated,ada@northwind.example,Northwind Labs,Batch zero update\n"
                    "B0-2,Nadia New,nadia@northwind.example,Northwind Labs,Batch zero create\n"
                    "B1-1,Clara Updated,clara@solstice.example,Solstice Systems,Batch one update\n"
                    "B1-2,Omar New,omar@solstice.example,Solstice Systems,Batch one create\n"
                    "B2-1,Vera Later,vera@solstice.example,Solstice Systems,Batch two not sent\n"
                ),
            )
            companies_csv = write_fixture(
                root,
                "multi_batch_companies.csv",
                (
                    "external_id,title,domain,stage\n"
                    "CO-1,Northwind Labs,northwind.example,expansion\n"
                ),
            )
            checkpoint_file = root / "import_undo.json"
            prewrite_observations: list[dict] = []

            def observe_before_rpc(attempt_idx, _msg):
                if attempt_idx == 2:
                    # An auth rejection on a retry cannot disprove a prior commit.
                    state.fail_upsert_status = 401
                if attempt_idx == 0:
                    # Durable checkpoint MUST already exist on disk BEFORE the first write RPC executes!
                    self.assertTrue(checkpoint_file.is_file())
                    snap = json.loads(checkpoint_file.read_text(encoding="utf-8"))
                    prewrite_observations.append(snap)

            state.on_upsert_request = observe_before_rpc
            # Accept batch 0 (attempt 0), then lose response (503) and refuse its retry (401).
            state.fail_upsert_after = 1
            state.fail_upsert_status = 503

            env = {"COMET_AGENT": FICTIONAL_TOKEN}
            stdout = io.StringIO()
            stderr = io.StringIO()
            with (
                patch.dict(os.environ, env, clear=True),
                contextlib.redirect_stdout(stdout),
                contextlib.redirect_stderr(stderr),
            ):
                rc = cd.main([
                    "import",
                    "--contacts", str(contacts_csv),
                    "--companies", str(companies_csv),
                    "--overwrite-fields",
                    "--batch-size", "2",
                    "--rpc-retries", "1",
                    "--apply",
                    "--destination", url,
                    "--workspace-id", WORKSPACE_A,
                    "--report", str(checkpoint_file),
                ])

            self.assertEqual(rc, 2)
            self.assertEqual(len(prewrite_observations), 1)
            self.assertEqual(prewrite_observations[0]["mode"], "apply_in_progress")
            self.assertEqual(prewrite_observations[0]["batches"]["contacts"][0]["status"], "in_flight")
            self.assertFalse(prewrite_observations[0]["recovery"]["automatic_restoration"])

            err_text = stderr.getvalue()
            self.assertIn(str(checkpoint_file), err_text)
            self.assertIn("No automatic restoration", err_text)
            self.assertNotIn(FICTIONAL_TOKEN, err_text)
            self.assertNotIn(FICTIONAL_TOKEN, stdout.getvalue())

            # Inspect persisted checkpoint file: 0600, secret-free, sanitized accepted receipt for batch 0,
            # batch 1 flagged ambiguous, batch 2 and companies marked not_sent.
            self.assertEqual(stat.S_IMODE(checkpoint_file.stat().st_mode), 0o600)
            raw_cp = checkpoint_file.read_text(encoding="utf-8")
            self.assertNotIn(FICTIONAL_TOKEN, raw_cp)
            saved = json.loads(raw_cp)

            self.assertEqual(saved["mode"], "partial_failure")
            self.assertTrue(saved["writes_performed"])
            self.assertFalse(saved["recovery"]["automatic_restoration"])
            self.assertFalse(saved["reversal"]["automatic_restoration"])
            self.assertEqual(saved["recovery"]["status"], "partial_failure_with_ambiguous_operations")
            self.assertTrue(saved["recovery"]["partial_writes_committed"])
            self.assertTrue(saved["recovery"]["has_ambiguous_operations"])

            c_batch_statuses = [b["status"] for b in saved["batches"]["contacts"]]
            self.assertEqual(c_batch_statuses, ["accepted", "ambiguous", "not_sent"])
            self.assertEqual([b["status"] for b in saved["batches"]["companies"]], ["not_sent"])

            # Sanitized receipt for batch 0 stored as accepted without raw notes blob.
            self.assertEqual(len(saved["execution"]["contact_batches"]), 1)
            b0_receipt = saved["execution"]["contact_batches"][0]
            self.assertEqual(b0_receipt["status"], "accepted")
            self.assertEqual(b0_receipt["summary"]["created"], 1)
            self.assertEqual(b0_receipt["summary"]["updated"], 1)
            for row_rec in b0_receipt["results"]:
                self.assertNotIn("notes", row_rec.get("contact") or {})

            # Ambiguous batch 1 recorded in both recovery and reversal with item identities.
            self.assertEqual(len(saved["recovery"]["ambiguous_batches"]), 1)
            amb = saved["recovery"]["ambiguous_batches"][0]
            self.assertEqual(amb["entity"], "contacts")
            self.assertEqual(amb["batch_index"], 1)
            self.assertEqual(amb["item_count"], 2)
            self.assertEqual(
                [x["external_id"] for x in amb["item_identities"]],
                ["B1-1", "B1-2"],
            )
            self.assertEqual(len(saved["reversal"]["ambiguous_operations"]), 1)

            # Reversal plan ONLY includes confirmed accepted Batch 0 writes (Ada restore + Nadia create),
            # NEVER unconfirmed Batch 1 (Clara) or unsent Batch 2 (Vera) or companies!
            restore_ids = [u["contact_id"] for u in saved["reversal"]["contact_updates_to_restore"]]
            self.assertEqual(restore_ids, [CONTACT_EXISTING])
            self.assertEqual(len(saved["reversal"]["created_contacts"]), 1)
            self.assertEqual(saved["reversal"]["created_contacts"][0]["external_id"], "B0-2")
            self.assertEqual(saved["reversal"]["company_updates_to_restore"], [])

            # Offline revert preview warns about ambiguous batch without writing.
            rev_preview = cd.run_revert(report_path=checkpoint_file, apply=False, suppress_created=True)
            self.assertFalse(rev_preview["writes_performed"])
            self.assertFalse(rev_preview["automatic_restoration"])
            self.assertEqual(len(rev_preview["ambiguous_operations"]), 1)
            self.assertEqual(rev_preview["planned_operations"]["contact_items"], 2)

            # revert --apply refuses by default while ambiguous operations exist!
            state.fail_upsert_after = None
            # A retry using either output flag must preserve the pre-import snapshot.
            original = checkpoint_file.read_bytes()
            attempts = state.upsert_attempts
            for output_flag in ("--report", "--checkpoint"):
                with patch.dict(os.environ, env, clear=True), contextlib.redirect_stderr(io.StringIO()):
                    rc = cd.main(["import", "--apply", "--contacts", str(contacts_csv),
                                  "--companies", str(companies_csv), "--overwrite-fields",
                                  "--destination", url, "--workspace-id", WORKSPACE_A,
                                  "--batch-size", "2", output_flag, str(checkpoint_file)])
                self.assertNotEqual(rc, 0)
                self.assertEqual(state.upsert_attempts, attempts)
                self.assertEqual(checkpoint_file.read_bytes(), original)

            with self.assertRaises(cd.PolicyError):
                cd.run_revert(
                    report_path=checkpoint_file,
                    apply=True,
                    destination=url,
                    workspace_id=WORKSPACE_A,
                    suppress_created=True,
                    environ=env,
                )

            # With explicit --allow-ambiguous-partial, confirmed Batch 0 writes are reverted safely.
            rev_applied = cd.run_revert(
                report_path=checkpoint_file,
                apply=True,
                destination=url,
                workspace_id=WORKSPACE_A,
                allow_ambiguous_partial=True,
                suppress_created=True,
                environ=env,
            )
            self.assertTrue(rev_applied["writes_performed"])
            self.assertEqual(state.contacts[CONTACT_EXISTING]["name"], "Ada Fictional")
            self.assertEqual(state.contacts[CONTACT_EXISTING]["notes"], "Initial onboarding note")
            nadia = next(c for c in state.contacts.values() if c["email"] == "nadia@northwind.example")
            self.assertTrue(nadia["suppressed"])

    def test_apply_without_report_creates_default_durable_checkpoint_and_handles_interrupt_and_401(self):
        state = MockHarksomeMcpState()
        state.seed_default_workspace()
        with start_mock_mcp_server(state) as url, tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            recovery_dir = root / "recovery"
            contacts_csv = write_fixture(
                root,
                "two_batches.csv",
                (
                    "external_id,name,email,company\n"
                    "R-1,Ada Patch,ada@northwind.example,Northwind Labs\n"
                    "R-2,Kira Second,kira@northwind.example,Northwind Labs\n"
                ),
            )

            # Case 1: CLI `import --apply` WITHOUT --report or --checkpoint fails on batch 2 with HTTP 401
            # (pre-commit auth rejection -> marked rejected, NOT ambiguous, and auto-checkpoint is persisted!).
            state.fail_upsert_after = 1
            state.fail_upsert_status = 401
            env = {"COMET_AGENT": FICTIONAL_TOKEN, "HARKSOME_RECOVERY_DIR": str(recovery_dir)}
            stderr = io.StringIO()
            with (
                patch.dict(os.environ, env, clear=True),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(stderr),
            ):
                rc = cd.main([
                    "import",
                    "--contacts", str(contacts_csv),
                    "--overwrite-fields",
                    "--batch-size", "1",
                    "--apply",
                    "--destination", url,
                    "--workspace-id", WORKSPACE_A,
                ])
            self.assertEqual(rc, 2)
            cp_files = list(recovery_dir.glob("import-*.checkpoint.json"))
            self.assertEqual(len(cp_files), 1)
            cp_path = cp_files[0]
            self.assertEqual(stat.S_IMODE(cp_path.stat().st_mode), 0o600)
            self.assertIn(str(cp_path), stderr.getvalue())
            cp_data = json.loads(cp_path.read_text(encoding="utf-8"))
            self.assertEqual([b["status"] for b in cp_data["batches"]["contacts"]], ["accepted", "rejected"])
            self.assertFalse(cp_data["recovery"]["has_ambiguous_operations"])
            self.assertFalse(cp_data["recovery"]["automatic_restoration"])

            # Because batch 2 was cleanly rejected (HTTP 401 before commit), revert --apply works immediately
            # without needing --allow-ambiguous-partial!
            state.fail_upsert_after = None
            rev_ok = cd.run_revert(
                report_path=cp_path,
                apply=True,
                destination=url,
                workspace_id=WORKSPACE_A,
                environ=env,
            )
            self.assertTrue(rev_ok["writes_performed"])
            self.assertEqual(state.contacts[CONTACT_EXISTING]["name"], "Ada Fictional")

            # Case 2: KeyboardInterrupt during in-flight batch flags ambiguous + exits 130 + saves checkpoint.
            int_cp = root / "interrupted.json"
            real_call = cd.McpClient.call_tool
            upsert_seen = {"n": 0}

            def interrupt_second_upsert(self_client, name, arguments=None, *, workspace_id=None, retry_transient=True):
                if name == "contact_bulk_upsert":
                    upsert_seen["n"] += 1
                    if upsert_seen["n"] == 2:
                        raise KeyboardInterrupt()
                return real_call(
                    self_client,
                    name,
                    arguments,
                    workspace_id=workspace_id,
                    retry_transient=retry_transient,
                )

            stderr_int = io.StringIO()
            with (
                patch.dict(os.environ, env, clear=True),
                patch.object(cd.McpClient, "call_tool", interrupt_second_upsert),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(stderr_int),
            ):
                rc_int = cd.main([
                    "import",
                    "--contacts", str(contacts_csv),
                    "--overwrite-fields",
                    "--batch-size", "1",
                    "--apply",
                    "--destination", url,
                    "--workspace-id", WORKSPACE_A,
                    "--checkpoint", str(int_cp),
                ])
            self.assertEqual(rc_int, 130)
            self.assertTrue(int_cp.is_file())
            int_data = json.loads(int_cp.read_text(encoding="utf-8"))
            self.assertEqual(int_data["mode"], "interrupted")
            self.assertTrue(int_data["recovery"]["interrupted"])
            self.assertFalse(int_data["recovery"]["automatic_restoration"])
            self.assertEqual([b["status"] for b in int_data["batches"]["contacts"]], ["accepted", "ambiguous"])

            # Case 3: Unclean SIGKILL crash checkpoint (still `apply_in_progress` with `in_flight` batch)
            # is detected as ambiguous by run_revert!
            crash_cp = root / "crashed_in_flight.json"
            crashed_payload = json.loads(json.dumps(int_data))
            crashed_payload["mode"] = "apply_in_progress"
            crashed_payload["recovery"]["ambiguous_batches"] = []
            crashed_payload["reversal"]["ambiguous_operations"] = []
            crashed_payload["batches"]["contacts"][1]["status"] = "in_flight"
            crash_cp.write_text(json.dumps(crashed_payload), encoding="utf-8")
            with self.assertRaises(cd.PolicyError):
                cd.run_revert(
                    report_path=crash_cp,
                    apply=True,
                    destination=url,
                    workspace_id=WORKSPACE_A,
                    environ=env,
                )


if __name__ == "__main__":
    unittest.main()
