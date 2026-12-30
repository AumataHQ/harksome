#!/usr/bin/env python3
"""Customer-friendly CSV preflight, mapping, reconciliation, import, export, and
reversible dry-run reporting for Harksome over MCP.

Safety invariants:
- Pure Python standard library (Python 3.10+), installation-free, no external services.
- Safe offline preview by default with zero network calls and zero writes.
- Every write (`import --apply` or `revert --apply`) requires an explicit `--destination`,
  explicit `--workspace-id`, and explicit `--apply`, and confirms workspace identity and
  MCP tool support (`tools/list`, `workspace_list`, `identity`, `capabilities`) before
  sending any mutation.
- Uses only existing bounded MCP operations (`contact_bulk_upsert`, `company_bulk_upsert`,
  `contact_export`, `company_export`) while enforcing both the 100-item batch ceiling and
  the 128 KiB (131,072-byte) `/mcp` JSON-RPC body ceiling.
- Never marks marketing consent / topic subscriptions by default, never clears existing
  suppression, never overwrites existing real contact emails, and never touches outreach,
  sender, permission, delegation, or billing settings.
- Credentials are read exclusively from an environment variable (default `COMET_AGENT`),
  never accepted as CLI arguments, and never printed or written into reports or exports.
- History transfers beyond contact/company CSV records and hard record/workspace deletion
  are separate operator-assisted procedures documented in `docs/customer-data.md`.
"""

from __future__ import annotations

import argparse
import contextlib
import csv
import datetime
import hashlib
import io
import json
import os
from pathlib import Path
import re
import sys
import time
from typing import Any
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener
from uuid import UUID, uuid4

SCHEMA_VERSION = 1
MCP_PROTOCOL_VERSION = "2025-11-25"

# Server-enforced MCP limits (mirroring src/mcp.rs and src/batch.rs).
MAX_BULK_ITEMS = 100
MAX_EXPORT_LIMIT = 200
MAX_MCP_REQUEST_BYTES = 131_072
SAFE_MCP_BATCH_BYTES = 120_000

DEFAULT_BATCH_SIZE = 50
DEFAULT_EXPORT_PAGE_SIZE = 200
DEFAULT_MAX_EXPORT_PAGES = 500
DEFAULT_RPC_TIMEOUT = 20
DEFAULT_RPC_RETRIES = 3
DEFAULT_RPC_BACKOFF = 1.0
MAX_RPC_BACKOFF = 15.0
DEFAULT_SOURCE = "csv_import"
DEFAULT_TOKEN_ENV = "COMET_AGENT"

# Field byte limits (UTF-8 encoded byte length, matching Rust str::len()).
MAX_REQUEST_ID_BYTES = 128
MAX_EXTERNAL_ID_BYTES = 128
MAX_SOURCE_BYTES = 120
MAX_CONTACT_NAME_BYTES = 200
MAX_EMAIL_BYTES = 320
MAX_CONTACT_COMPANY_BYTES = 200
MAX_COMPANY_TITLE_BYTES = 250
MAX_STAGE_BYTES = 120
MAX_NOTES_BYTES = 10_000
MAX_DOMAIN_BYTES = 253
MAX_WEBSITE_BYTES = 500
MAX_INDUSTRY_BYTES = 200
MAX_SIZE_BYTES = 100
MAX_LOCATION_BYTES = 200
MAX_ATTR_KEY_BYTES = 80
MAX_ATTR_VALUE_BYTES = 1_000
MAX_COMPANY_ATTRS = 50
MAX_COMPANY_CONTACTS = 100
MAX_PROPERTIES_BYTES = 16_384

MISSING_EMAIL_DOMAIN = "no-email.invalid"
RESERVED_COMPANY_ATTRIBUTES = frozenset({"domain", "twenty", "twenty_id", "twenty_workspace"})

# Mirroring src/batch.rs::FREE_EMAIL_DOMAINS so personal webmail domains never falsely link companies.
FREE_EMAIL_DOMAINS = frozenset({
    "gmail.com",
    "googlemail.com",
    "yahoo.com",
    "ymail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "msn.com",
    "icloud.com",
    "me.com",
    "mac.com",
    "proton.me",
    "protonmail.com",
    "aol.com",
})

_VALID_TRANSPORTS = frozenset({"simulation", "restricted"})
_VALID_MODES = frozenset({"upsert", "create_only", "update_only"})
_TRANSIENT_HTTP_CODES = frozenset({408, 429, 500, 502, 503, 504})

_HOST_LABEL_RE = re.compile(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?$")
_ENV_NAME_RE = re.compile(r"^[A-Z][A-Z0-9_]{1,63}$")
_TOKEN_NORMALIZE_RE = re.compile(r"[^a-z0-9]+")
_FORBIDDEN_SECRET_FLAGS = frozenset({
    "--token",
    "--bearer",
    "--bearer-token",
    "--api-key",
    "--apikey",
    "--password",
    "--secret",
    "--auth",
    "--authorization",
    "--agent-token",
})

# Canonical contact CSV export header order (lossless roundtrip compatible).
CONTACT_EXPORT_COLUMNS = (
    "id",
    "name",
    "email",
    "company",
    "notes",
    "suppressed",
    "version",
    "updated_at",
    "canonical_contact_id",
    "is_alias",
    "alias_emails",
    "topics",
    "linkedin_url",
    "addresses_json",
    "record_ids",
)

# Canonical company CSV export header order (lossless roundtrip compatible).
COMPANY_EXPORT_COLUMNS = (
    "id",
    "title",
    "domain",
    "website",
    "industry",
    "size",
    "location",
    "stage",
    "notes",
    "parent_id",
    "attributes_json",
    "contact_ids",
    "version",
    "created_at",
    "updated_at",
    "child_count",
    "source_metadata_json",
)

# Canonical contact import target field names.
CONTACT_CANONICAL_FIELDS = frozenset({
    "id",
    "external_id",
    "name",
    "first_name",
    "middle_name",
    "last_name",
    "email",
    "company",
    "company_domain",
    "company_external_id",
    "notes",
    "source",
    "suppressed",
    "marketing_consent",
    "ignore",
})

# Canonical company import target field names.
COMPANY_CANONICAL_FIELDS = frozenset({
    "id",
    "external_id",
    "title",
    "domain",
    "website",
    "industry",
    "size",
    "location",
    "city",
    "state",
    "country",
    "stage",
    "notes",
    "parent_id",
    "contact_ids",
    "attributes_json",
    "ignore",
})

# Common CRM header aliases -> canonical contact field.
CONTACT_HEADER_ALIASES: dict[str, str] = {
    # Harksome / UUID identity
    "harksome_id": "id",
    "comet_id": "id",
    "contact_uuid": "id",
    # External IDs (HubSpot, Salesforce, Pipedrive, Twenty, Apollo, generic)
    "external_id": "external_id",
    "source_id": "external_id",
    "legacy_id": "external_id",
    "crm_id": "external_id",
    "hs_object_id": "external_id",
    "hubspot_id": "external_id",
    "hubspot_contact_id": "external_id",
    "salesforce_id": "external_id",
    "sf_id": "external_id",
    "pipedrive_id": "external_id",
    "twenty_id": "external_id",
    "person_id": "external_id",
    "contact_id": "external_id",
    "record_id": "external_id",
    # Name fields
    "name": "name",
    "full_name": "name",
    "contact_name": "name",
    "person_name": "name",
    "display_name": "name",
    "lead_name": "name",
    "first_name": "first_name",
    "firstname": "first_name",
    "given_name": "first_name",
    "fname": "first_name",
    "middle_name": "middle_name",
    "middlename": "middle_name",
    "last_name": "last_name",
    "lastname": "last_name",
    "surname": "last_name",
    "family_name": "last_name",
    "lname": "last_name",
    # Email
    "email": "email",
    "email_address": "email",
    "primary_email": "email",
    "work_email": "email",
    "business_email": "email",
    "contact_email": "email",
    "e_mail": "email",
    "e_mail_address": "email",
    "emails_primary_email": "email",
    "emails_primaryemail": "email",
    "email_1": "email",
    # Company association
    "company": "company",
    "company_name": "company",
    "organization": "company",
    "organization_name": "company",
    "org": "company",
    "org_name": "company",
    "account": "company",
    "account_name": "company",
    "employer": "company",
    "associated_company": "company",
    "company_domain": "company_domain",
    "account_domain": "company_domain",
    "company_website": "company_domain",
    "organization_domain": "company_domain",
    "company_external_id": "company_external_id",
    "company_id": "company_external_id",
    "account_id": "company_external_id",
    "organization_id": "company_external_id",
    "associated_company_id": "company_external_id",
    # Notes & provenance
    "notes": "notes",
    "note": "notes",
    "description": "notes",
    "comments": "notes",
    "comment": "notes",
    "summary": "notes",
    "context": "notes",
    "background": "notes",
    "source": "source",
    "lead_source": "source",
    "import_source": "source",
    "origin": "source",
    # Protective suppression / opt-out signals (one-way true -> suppressed=True)
    "suppressed": "suppressed",
    "do_not_contact": "suppressed",
    "do_not_email": "suppressed",
    "dnc": "suppressed",
    "opted_out": "suppressed",
    "opt_out": "suppressed",
    "email_opt_out": "suppressed",
    "has_opted_out_of_email": "suppressed",
    "hs_email_optout": "suppressed",
    "unsubscribed": "suppressed",
    "unsubscribed_from_all_email": "suppressed",
    "bounced": "suppressed",
    "hard_bounce": "suppressed",
    "email_bounced": "suppressed",
    "complained": "suppressed",
    "spam_complaint": "suppressed",
    "blocked": "suppressed",
    # Marketing consent / opt-in columns (NEVER marked as opt-in consent on import!)
    "marketing_consent": "marketing_consent",
    "consent": "marketing_consent",
    "consent_status": "marketing_consent",
    "email_consent": "marketing_consent",
    "opt_in": "marketing_consent",
    "opted_in": "marketing_consent",
    "email_opt_in": "marketing_consent",
    "marketing_opt_in": "marketing_consent",
    "newsletter": "marketing_consent",
    "newsletter_opt_in": "marketing_consent",
    "subscribed": "marketing_consent",
    "subscription_status": "marketing_consent",
    "email_subscription_status": "marketing_consent",
    "marketing_contact_status": "marketing_consent",
    "hs_marketable_status": "marketing_consent",
    "topics": "marketing_consent",
    "subscribed_topics": "marketing_consent",
    "gdpr_consent": "marketing_consent",
    "permission_status": "marketing_consent",
    "lawful_basis": "marketing_consent",
}

# Read-only Harksome contact export metadata columns (cleanly recognized on roundtrip).
CONTACT_EXPORT_METADATA_TOKENS = frozenset({
    "version",
    "updated_at",
    "created_at",
    "canonical_contact_id",
    "is_alias",
    "alias_emails",
    "addresses_json",
    "record_ids",
    "linkedin_url",
})

# Recognized optional context columns that can be appended to notes if --append-extra-to-notes is set.
CONTACT_CONTEXT_COLUMN_LABELS: dict[str, str] = {
    "job_title": "Job title",
    "title": "Job title",
    "role": "Role",
    "position": "Job title",
    "department": "Department",
    "phone": "Phone",
    "phone_number": "Phone",
    "work_phone": "Phone",
    "mobile": "Mobile",
    "mobile_phone": "Mobile",
    "linkedin": "LinkedIn",
    "linkedin_profile": "LinkedIn",
    "linkedin_url": "LinkedIn",
    "city": "City",
    "state": "State",
    "country": "Country",
    "location": "Location",
    "tags": "Tags",
    "owner": "Owner",
}

# Common CRM header aliases -> canonical company field.
COMPANY_HEADER_ALIASES: dict[str, str] = {
    # Harksome / UUID identity
    "harksome_id": "id",
    "comet_id": "id",
    "company_uuid": "id",
    "record_uuid": "id",
    # External IDs
    "external_id": "external_id",
    "source_id": "external_id",
    "legacy_id": "external_id",
    "crm_id": "external_id",
    "hs_object_id": "external_id",
    "hubspot_id": "external_id",
    "hubspot_company_id": "external_id",
    "salesforce_id": "external_id",
    "sf_id": "external_id",
    "account_id": "external_id",
    "company_id": "external_id",
    "organization_id": "external_id",
    "org_id": "external_id",
    "pipedrive_id": "external_id",
    "twenty_id": "external_id",
    "record_id": "external_id",
    # Title / Name
    "title": "title",
    "name": "title",
    "company": "title",
    "company_name": "title",
    "account_name": "title",
    "account": "title",
    "organization": "title",
    "organization_name": "title",
    "org_name": "title",
    # Domain & Website
    "domain": "domain",
    "company_domain": "domain",
    "company_domain_name": "domain",
    "domain_name": "domain",
    "domainname": "domain",
    "website_domain": "domain",
    "primary_domain": "domain",
    "email_domain": "domain",
    "website": "website",
    "website_url": "website",
    "url": "website",
    "homepage": "website",
    "web": "website",
    "company_website": "website",
    "domain_link": "website",
    # Firmographics
    "industry": "industry",
    "sector": "industry",
    "vertical": "industry",
    "category": "industry",
    "size": "size",
    "company_size": "size",
    "employees": "size",
    "employee_count": "size",
    "number_of_employees": "size",
    "numberofemployees": "size",
    "headcount": "size",
    "team_size": "size",
    "location": "location",
    "headquarters": "location",
    "hq": "location",
    "hq_location": "location",
    "address": "location",
    "region": "location",
    "city": "city",
    "state": "state",
    "state_region": "state",
    "province": "state",
    "country": "country",
    "country_region": "country",
    # Stage, notes, links, attributes
    "stage": "stage",
    "lifecycle_stage": "stage",
    "lifecyclestage": "stage",
    "status": "stage",
    "account_stage": "stage",
    "company_stage": "stage",
    "tier": "stage",
    "type": "stage",
    "account_type": "stage",
    "notes": "notes",
    "note": "notes",
    "description": "notes",
    "about": "notes",
    "summary": "notes",
    "comments": "notes",
    "parent_id": "parent_id",
    "parent_company_id": "parent_id",
    "contact_ids": "contact_ids",
    "linked_contact_ids": "contact_ids",
    "contact_uuids": "contact_ids",
    "attributes_json": "attributes_json",
    "attributes": "attributes_json",
}

COMPANY_EXPORT_METADATA_TOKENS = frozenset({
    "version",
    "created_at",
    "updated_at",
    "child_count",
    "source_metadata_json",
    "kind",
})

_SUPPRESS_TRUE_VALUES = frozenset({
    "true",
    "1",
    "yes",
    "y",
    "suppressed",
    "do_not_contact",
    "do not contact",
    "dnc",
    "opted_out",
    "opted out",
    "opt_out",
    "opt-out",
    "opt out",
    "unsubscribed",
    "bounced",
    "hard_bounce",
    "complained",
    "spam",
    "blocked",
})

_SUPPRESS_FALSE_VALUES = frozenset({
    "",
    "false",
    "0",
    "no",
    "n",
    "none",
    "null",
    "n/a",
    "na",
    "active",
    "ok",
})

_CONSENT_OPTOUT_VALUES = frozenset({
    "unsubscribed",
    "opted_out",
    "opted out",
    "opt_out",
    "opt-out",
    "opt out",
    "withdrawn",
    "revoked",
    "do_not_contact",
    "do not contact",
    "dnc",
    "suppressed",
    "bounced",
    "hard_bounce",
    "complained",
    "spam",
    "blocked",
    "denied",
    "declined",
})

_CONSENT_NEUTRAL_VALUES = frozenset({
    "",
    "false",
    "0",
    "no",
    "n",
    "none",
    "null",
    "n/a",
    "na",
    "unknown",
    "pending",
    "not_subscribed",
    "not subscribed",
    "non-marketing",
    "non_marketing",
    "unconfirmed",
})


class CustomerDataError(RuntimeError):
    """Base error raised by the Harksome customer data CLI."""


class PolicyError(CustomerDataError):
    """Non-retryable safety, destination, identity, capability, or secret-hygiene refusal."""


class AuthError(CustomerDataError):
    """Non-retryable authentication or authorization refusal."""


class ValidationError(CustomerDataError):
    """Non-retryable CSV, mapping, or schema validation failure."""


class TransientRpcError(CustomerDataError):
    """Retryable transport or temporary HTTP error calling MCP."""

    def __init__(self, message: str, *, retry_after: float | None = None):
        super().__init__(message)
        self.retry_after = retry_after


class PartialApplyError(CustomerDataError):
    """Raised when `--apply` fails or is interrupted after checkpointing preflight state.

    Never claims automatic restoration; carries the durable checkpoint path (when configured)
    and the sanitized partial report with accepted receipts and flagged ambiguous batches.
    """

    def __init__(
        self,
        message: str,
        *,
        checkpoint_path: Path | None = None,
        report: dict[str, Any] | None = None,
        interrupted: bool = False,
        cause: BaseException | None = None,
    ):
        super().__init__(message)
        self.checkpoint_path = checkpoint_path
        self.report = report
        self.interrupted = interrupted
        self.cause = cause


class _NoRedirectHandler(HTTPRedirectHandler):
    """Refuse all HTTP 3xx redirects so MCP requests and bearer tokens are never redirected."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        if fp is not None:
            with contextlib.suppress(Exception):
                fp.close()
        raise PolicyError(f"Refusing HTTP redirect ({code}) on MCP endpoint")


# ---------------------------------------------------------------------------
# Basic validation, normalization, and secret hygiene helpers
# ---------------------------------------------------------------------------


def utf8_len(value: str) -> int:
    return len(value.encode("utf-8"))


def normalize_header_token(header: str) -> str:
    cleaned = header.strip().lstrip("\ufeff").lower()
    return _TOKEN_NORMALIZE_RE.sub("_", cleaned).strip("_")


def parse_uuid(value: Any, label: str = "UUID") -> str:
    if not isinstance(value, str):
        raise ValidationError(f"{label} must be a canonical UUID string")
    raw = value.strip()
    if len(raw) != 36 or "\x00" in raw:
        raise ValidationError(f"{label} must be a canonical UUID string")
    try:
        parsed = UUID(raw)
    except ValueError as exc:
        raise ValidationError(f"{label} must be a canonical UUID string") from exc
    if parsed.int == 0:
        raise ValidationError(f"{label} must not be the nil UUID")
    return str(parsed)


def try_parse_uuid(value: Any) -> str | None:
    try:
        return parse_uuid(value)
    except ValidationError:
        return None


def _has_forbidden_control_chars(value: str, *, allow_multiline: bool = False) -> bool:
    for ch in value:
        code = ord(ch)
        if code == 0 or code == 0x7F:
            return True
        if code < 0x20:
            if allow_multiline and ch in ("\n", "\r", "\t"):
                continue
            return True
    return False


def is_missing_email(email: str | None) -> bool:
    """Return True when email is blank or uses Harksome's exact @no-email.invalid domain."""
    if email is None:
        return True
    trimmed = email.strip()
    if not trimmed:
        return True
    if "@" not in trimmed:
        return False
    _local, domain = trimmed.split("@", 1)
    if "@" in domain:
        return False
    domain = domain[:-1] if domain.endswith(".") else domain
    return domain.lower() == MISSING_EMAIL_DOMAIN


def derive_missing_email_placeholder(source: str, external_id: str) -> str:
    """Match src/batch.rs::derive_missing_email_placeholder exactly."""
    norm_source = source.strip().lower()
    norm_ext = external_id.strip()
    payload = f"comet-missing-email-v1\x00{norm_source}\x00{norm_ext}".encode("utf-8")
    token = hashlib.sha256(payload).digest()[:16].hex()
    return f"missing-{token}@{MISSING_EMAIL_DOMAIN}"


def normalize_email(raw: str) -> str:
    """Validate and lowercase an email address matching Harksome's server checks."""
    if not isinstance(raw, str):
        raise ValidationError("Email must be a string")
    trimmed = raw.strip()
    if (
        not trimmed
        or utf8_len(trimmed) > MAX_EMAIL_BYTES
        or _has_forbidden_control_chars(trimmed)
        or any(ch.isspace() for ch in trimmed)
    ):
        raise ValidationError("Invalid email address")
    parts = trimmed.split("@")
    if len(parts) != 2:
        raise ValidationError("Invalid email address")
    local, domain = parts
    if (
        not local
        or len(local) > 64
        or local.startswith(".")
        or local.endswith(".")
        or ".." in local
    ):
        raise ValidationError("Invalid email address")
    domain_clean = domain[:-1] if domain.endswith(".") else domain
    if (
        not domain_clean
        or len(domain_clean) > 253
        or "." not in domain_clean
        or domain_clean.startswith(".")
        or domain_clean.endswith(".")
        or ".." in domain_clean
    ):
        raise ValidationError("Invalid email address")
    labels = domain_clean.split(".")
    if any(not _HOST_LABEL_RE.fullmatch(label) for label in labels):
        raise ValidationError("Invalid email address")
    return trimmed.lower()


def extract_email_domain(email: str) -> str | None:
    if not email or "@" not in email or is_missing_email(email):
        return None
    _, domain = email.rsplit("@", 1)
    domain = domain.strip().lower().rstrip(".")
    return domain or None


def normalize_domain(raw: str) -> tuple[str, str | None]:
    """Normalize a domain or URL into `(bare_domain, derived_website_or_none)`."""
    if not isinstance(raw, str):
        raise ValidationError("Domain must be text")
    trimmed = raw.strip()
    if not trimmed or _has_forbidden_control_chars(trimmed):
        raise ValidationError("Invalid domain")

    derived_website: str | None = None
    candidate = trimmed
    if "://" in trimmed:
        parsed = urlsplit(trimmed)
        if parsed.scheme.lower() not in ("http", "https"):
            raise ValidationError("Company domain URL must use http or https")
        if parsed.username or parsed.password:
            raise ValidationError("Company URL must not contain embedded credentials")
        host = (parsed.hostname or "").strip().lower().rstrip(".")
        if not host:
            raise ValidationError("Invalid domain URL")
        derived_website = trimmed
        candidate = host
    elif "/" in trimmed or "?" in trimmed or "#" in trimmed:
        parsed = urlsplit("https://" + trimmed)
        if parsed.username or parsed.password:
            raise ValidationError("Company URL must not contain embedded credentials")
        host = (parsed.hostname or "").strip().lower().rstrip(".")
        if not host:
            raise ValidationError("Invalid domain")
        derived_website = "https://" + trimmed
        candidate = host
    else:
        if "@" in trimmed or ":" in trimmed:
            raise ValidationError("Invalid domain")
        candidate = trimmed.lower().rstrip(".")

    if candidate.startswith("www.") and candidate.count(".") >= 2:
        candidate = candidate[4:]

    if (
        len(candidate) < 3
        or utf8_len(candidate) > MAX_DOMAIN_BYTES
        or "." not in candidate
        or candidate.startswith(".")
        or candidate.endswith(".")
        or ".." in candidate
        or any(ch.isspace() for ch in candidate)
    ):
        raise ValidationError("Invalid domain")
    labels = candidate.split(".")
    if any(not _HOST_LABEL_RE.fullmatch(label) for label in labels):
        raise ValidationError("Invalid domain")
    return candidate, derived_website


def normalize_website(raw: str) -> tuple[str, str | None]:
    """Validate a company website string and extract its domain if valid."""
    if not isinstance(raw, str):
        raise ValidationError("Website must be text")
    trimmed = raw.strip()
    if not trimmed or _has_forbidden_control_chars(trimmed):
        raise ValidationError("Invalid website")
    if utf8_len(trimmed) > MAX_WEBSITE_BYTES:
        raise ValidationError(f"Website exceeds {MAX_WEBSITE_BYTES} bytes")
    url_candidate = trimmed if "://" in trimmed else f"https://{trimmed}"
    parsed = urlsplit(url_candidate)
    if parsed.scheme.lower() not in ("http", "https"):
        raise ValidationError("Website must use http or https")
    if parsed.username or parsed.password:
        raise ValidationError("Website must not contain embedded credentials")
    if not parsed.hostname:
        raise ValidationError("Website missing hostname")
    domain: str | None = None
    with contextlib.suppress(ValidationError):
        domain, _ = normalize_domain(parsed.hostname)
    return trimmed, domain


def validate_token_env_name(name: str) -> str:
    if not isinstance(name, str) or not _ENV_NAME_RE.fullmatch(name):
        raise PolicyError(
            "--token-env must be an uppercase environment variable name (e.g. COMET_AGENT), "
            "never a raw token value"
        )
    return name


def load_agent_token(token_env: str = DEFAULT_TOKEN_ENV, environ: dict[str, str] | None = None) -> str:
    env_name = validate_token_env_name(token_env)
    env = os.environ if environ is None else environ
    token = env.get(env_name)
    if (
        not isinstance(token, str)
        or not token
        or any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in token)
    ):
        raise AuthError(f"Provide a valid single-agent Harksome bearer token via {env_name}")
    return token


def parse_destination_url(raw: str) -> str:
    """Validate explicit MCP destination and normalize to exact `/mcp` URL.

    Allows:
    - `https://<bare-hostname>` or `https://<bare-hostname>/mcp`
    - `<bare-hostname>` (normalized to `https://<bare-hostname>/mcp`)
    - `http://127.0.0.1:<port>` or `http://127.0.0.1:<port>/mcp` (loopback testing only)

    Rejects embedded credentials, queries, fragments, non-loopback HTTP, explicit HTTPS ports,
    and unexpected paths.
    """
    if not isinstance(raw, str) or not raw.strip():
        raise PolicyError("Explicit --destination is required")
    candidate = raw.strip()
    if _has_forbidden_control_chars(candidate) or any(ch.isspace() for ch in candidate):
        raise PolicyError("Destination must not contain whitespace or control characters")
    if "://" not in candidate:
        if "/" in candidate or "@" in candidate or "?" in candidate or "#" in candidate or ":" in candidate:
            raise PolicyError(
                "Destination must be a bare HTTPS hostname or an explicit https://<host>/mcp "
                "(or http://127.0.0.1:<port>/mcp) URL"
            )
        candidate = f"https://{candidate}/mcp"

    parts = urlsplit(candidate)
    if parts.username or parts.password:
        raise PolicyError("Destination URL must not contain embedded credentials")
    if parts.query or parts.fragment:
        raise PolicyError("Destination URL must not contain query parameters or fragments")
    if parts.path not in ("", "/", "/mcp"):
        raise PolicyError("Destination MCP path must be /mcp")

    if parts.scheme == "https":
        host = (parts.hostname or "").lower()
        labels = host.split(".")
        if (
            parts.port is not None
            or len(labels) < 2
            or any(not _HOST_LABEL_RE.fullmatch(label) for label in labels)
        ):
            raise PolicyError("HTTPS destination requires a valid bare hostname without an explicit port")
        return f"https://{host}/mcp"

    if parts.scheme == "http":
        if parts.hostname != "127.0.0.1" or parts.port is None or not (1 <= parts.port <= 65535):
            raise PolicyError("Plain HTTP destination is allowed on 127.0.0.1:<port> loopback only")
        return f"http://127.0.0.1:{parts.port}/mcp"

    raise PolicyError("Unsupported destination scheme; use https:// or local 127.0.0.1 http://")


def check_cli_arguments_for_secrets(argv: list[str], *, secrets: list[str] | None = None) -> None:
    """Reject credentials passed in CLI flags or arguments."""
    for raw_arg in argv:
        lower = raw_arg.lower()
        flag_name = lower.split("=", 1)[0]
        if flag_name in _FORBIDDEN_SECRET_FLAGS:
            raise PolicyError(
                f"Refusing credential flag {flag_name!r}; supply bearer tokens via environment "
                f"variable ({DEFAULT_TOKEN_ENV}) only"
            )
        if "bearer " in lower or "authorization:" in lower:
            raise PolicyError("Refusing bearer credential or Authorization header in CLI arguments")
        if "://" in raw_arg:
            with contextlib.suppress(ValueError):
                parsed = urlsplit(raw_arg)
                if parsed.username or parsed.password:
                    raise PolicyError("Refusing URL with embedded credentials in CLI arguments")
        if secrets:
            for secret in secrets:
                if secret and len(secret) >= 8 and secret in raw_arg:
                    raise PolicyError("Refusing secret credential value in CLI arguments")


def collect_active_secrets(
    token_env: str = DEFAULT_TOKEN_ENV,
    *,
    loaded_token: str | None = None,
    environ: dict[str, str] | None = None,
) -> list[str]:
    env = os.environ if environ is None else environ
    found: list[str] = []
    for candidate in (
        loaded_token,
        env.get(token_env) if _ENV_NAME_RE.fullmatch(token_env or "") else None,
        env.get(DEFAULT_TOKEN_ENV),
        env.get("COMET_HUMAN"),
        env.get("COMET_OWNER_TOKEN"),
        env.get("COMET_ADMIN_TOKEN"),
    ):
        if isinstance(candidate, str) and len(candidate) >= 8 and candidate not in found:
            found.append(candidate)
    return found


def assert_no_secrets_in_text(text: str, secrets: list[str]) -> str:
    for secret in secrets:
        if secret and len(secret) >= 8 and secret in text:
            raise PolicyError("Refusing to emit or write output containing a credential")
    return text


def redact_secrets(text: str, secrets: list[str]) -> str:
    cleaned = text
    for secret in secrets:
        if secret and len(secret) >= 8 and secret in cleaned:
            cleaned = cleaned.replace(secret, "[REDACTED]")
    return cleaned


def _atomic_write_text(path: Path | str, text: str, *, secrets: list[str] | None = None, exclusive: bool = False) -> Path:
    if secrets:
        assert_no_secrets_in_text(text, secrets)
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.with_name(f".{target.name}.{os.getpid()}.{uuid4().hex}.tmp")
    fd = os.open(str(tmp), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        try:
            data = text.encode("utf-8")
            view = memoryview(data)
            written = 0
            while written < len(view):
                written += os.write(fd, view[written:])
            os.fsync(fd)
        finally:
            os.close(fd)
        if exclusive:
            # Publish the complete snapshot only when no previous run owns this path.
            try:
                os.link(tmp, target)
            except FileExistsError:
                raise PolicyError("Recovery report already exists. Keep it and choose a new path.") from None
            tmp.unlink()
        else:
            os.replace(tmp, target)
    except Exception:
        with contextlib.suppress(OSError):
            tmp.unlink()
        raise
    try:
        dir_fd = os.open(str(target.parent), os.O_RDONLY)
        try:
            os.fsync(dir_fd)
        finally:
            os.close(dir_fd)
    except OSError:
        pass
    return target


def _parse_retry_after(headers: Any) -> float | None:
    if headers is None:
        return None
    raw = headers.get("Retry-After")
    if not raw:
        return None
    try:
        seconds = float(raw.strip())
    except ValueError:
        return None
    if seconds < 0:
        return None
    return min(seconds, MAX_RPC_BACKOFF)


def _utc_now_iso() -> str:
    return datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z")


# ---------------------------------------------------------------------------
# Streamable HTTP MCP Client (matching scripts/watch.py and src/mcp.rs)
# ---------------------------------------------------------------------------


def _parse_mcp_response_body(content_type: str, raw_bytes: bytes, expected_id: str) -> dict[str, Any]:
    ct = (content_type or "").lower()
    if ct.startswith("text/event-stream"):
        text = raw_bytes.decode("utf-8", errors="strict")
        for line in text.splitlines():
            if line.startswith("data:"):
                data_part = line[5:].strip()
                if not data_part:
                    continue
                msg = json.loads(data_part)
                if isinstance(msg, dict) and msg.get("id") == expected_id:
                    return msg
        raise TransientRpcError("SSE stream ended without a matching JSON-RPC response")
    msg = json.loads(raw_bytes.decode("utf-8", errors="strict"))
    if not isinstance(msg, dict):
        raise CustomerDataError("Malformed JSON-RPC response envelope")
    return msg


class McpClient:
    """Bounded stdlib Streamable HTTP MCP client for Harksome `/mcp`."""

    def __init__(
        self,
        destination: str,
        *,
        token: str,
        timeout: int = DEFAULT_RPC_TIMEOUT,
        retries: int = DEFAULT_RPC_RETRIES,
        base_backoff: float = DEFAULT_RPC_BACKOFF,
        sleep=time.sleep,
    ):
        self.url = parse_destination_url(destination)
        if (
            not isinstance(token, str)
            or not token
            or any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in token)
        ):
            raise AuthError("Invalid agent bearer token")
        self._token = token
        self.timeout = timeout
        self.retries = retries
        self.base_backoff = base_backoff
        self._sleep = sleep

    def _post_once(self, method: str, params: dict[str, Any], label: str) -> Any:
        req_id = str(uuid4())
        payload = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        }
        encoded = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
        if len(encoded) > MAX_MCP_REQUEST_BYTES:
            raise PolicyError(
                f"MCP request for {label} is {len(encoded)} bytes, exceeding the "
                f"{MAX_MCP_REQUEST_BYTES}-byte /mcp limit"
            )
        headers = {
            "Authorization": "Bearer " + self._token,
            "MCP-Protocol-Version": MCP_PROTOCOL_VERSION,
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        req = Request(self.url, data=encoded)
        for key, value in headers.items():
            req.add_unredirected_header(key, value)

        opener = build_opener(ProxyHandler({}), _NoRedirectHandler())
        try:
            with opener.open(req, timeout=self.timeout) as resp:
                content_type = resp.headers.get("Content-Type", "")
                raw_bytes = resp.read()
        except PolicyError:
            raise
        except HTTPError as exc:
            code = exc.code
            retry_after = _parse_retry_after(exc.headers)
            with contextlib.suppress(Exception):
                exc.close()
            if code in (401, 403):
                raise AuthError(f"Harksome rejected {label} (HTTP {code})") from None
            if 300 <= code < 400:
                raise PolicyError(f"Refusing HTTP redirect ({code}) on MCP endpoint") from None
            if code == 413:
                raise PolicyError(
                    f"Harksome rejected {label}: request exceeded the 128 KiB /mcp body limit (HTTP 413)"
                ) from None
            if code in _TRANSIENT_HTTP_CODES:
                raise TransientRpcError(
                    f"Harksome temporarily unavailable for {label} (HTTP {code})",
                    retry_after=retry_after,
                ) from None
            raise CustomerDataError(f"Harksome HTTP error {code} for {label}") from None
        except (URLError, TimeoutError, OSError) as exc:
            raise TransientRpcError(f"Transient transport error calling {label}: {exc}") from exc

        try:
            msg = _parse_mcp_response_body(content_type, raw_bytes, req_id)
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise TransientRpcError(f"Malformed JSON response from Harksome for {label}") from exc

        if msg.get("id") != req_id:
            raise CustomerDataError(f"Mismatched JSON-RPC response id for {label}")
        if "error" in msg:
            err_obj = msg.get("error")
            err_msg = err_obj.get("message") if isinstance(err_obj, dict) else "declined"
            safe_msg = redact_secrets(str(err_msg), [self._token])
            raise CustomerDataError(f"Harksome JSON-RPC error for {label}: {safe_msg}")
        if "result" not in msg or not isinstance(msg["result"], dict):
            raise CustomerDataError(f"Malformed JSON-RPC result for {label}")
        return msg["result"]

    def _request_with_retries(
        self,
        method: str,
        params: dict[str, Any],
        label: str,
        *,
        retry_transient: bool = True,
    ) -> dict[str, Any]:
        attempt = 0
        while True:
            try:
                return self._post_once(method, params, label)
            except (AuthError, PolicyError, ValidationError):
                if attempt:
                    # A refusal on retry says nothing about an earlier lost response.
                    raise CustomerDataError("An earlier attempt may have committed. Reconcile before retrying.") from None
                raise
            except (TransientRpcError, URLError, TimeoutError, ConnectionError) as exc:
                if not retry_transient or attempt >= self.retries:
                    raise
                retry_after = getattr(exc, "retry_after", None)
                delay = min(MAX_RPC_BACKOFF, self.base_backoff * (2**attempt))
                if retry_after is not None:
                    delay = min(MAX_RPC_BACKOFF, max(delay, float(retry_after)))
                attempt += 1
                if delay > 0:
                    self._sleep(delay)

    def list_tools(self) -> dict[str, dict[str, Any]]:
        result = self._request_with_retries("tools/list", {}, "tools/list", retry_transient=True)
        tools_list = result.get("tools")
        if not isinstance(tools_list, list):
            raise PolicyError("Malformed tools/list response from Harksome")
        catalog: dict[str, dict[str, Any]] = {}
        for entry in tools_list:
            if isinstance(entry, dict) and isinstance(entry.get("name"), str):
                catalog[entry["name"]] = entry
        return catalog

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any] | None = None,
        *,
        workspace_id: str | None = None,
        retry_transient: bool = True,
    ) -> dict[str, Any]:
        call_args = dict(arguments or {})
        if workspace_id is not None and name != "workspace_list":
            call_args["workspace_id"] = parse_uuid(workspace_id, "workspace_id")
        result = self._request_with_retries(
            "tools/call",
            {"name": name, "arguments": call_args},
            name,
            retry_transient=retry_transient,
        )
        if result.get("isError"):
            detail = _extract_tool_error(result, self._token)
            raise CustomerDataError(f"Harksome declined {name}: {detail}")
        if "structuredContent" in result and isinstance(result["structuredContent"], dict):
            return result["structuredContent"]
        content = result.get("content")
        if isinstance(content, list) and content:
            first = content[0]
            if isinstance(first, dict) and isinstance(first.get("text"), str):
                try:
                    parsed = json.loads(first["text"])
                    if isinstance(parsed, dict):
                        return parsed
                except json.JSONDecodeError:
                    pass
        raise CustomerDataError(f"Harksome omitted structuredContent for {name}")

    def verify_workspace_and_tools(
        self,
        *,
        workspace_id: str,
        required_tools: list[str] | tuple[str, ...],
        require_write: bool = False,
        expect_agent: str | None = None,
        expect_workspace_name: str | None = None,
        allow_restricted_live: bool = False,
    ) -> dict[str, Any]:
        """Confirm MCP tool support, workspace membership, agent identity, and write capability."""
        target_ws = parse_uuid(workspace_id, "workspace_id")
        expected_agent_id = parse_uuid(expect_agent, "--expect-agent") if expect_agent else None

        # 1. Confirm server tool catalog and input schemas via tools/list.
        tool_catalog = self.list_tools()
        needed = sorted(set(required_tools) | {"identity", "capabilities"})
        missing_tools = [t for t in needed if t not in tool_catalog]
        if missing_tools:
            raise PolicyError(
                "Destination MCP server is missing required tool(s): " + ", ".join(missing_tools)
            )
        for tool_name in needed:
            schema = tool_catalog[tool_name].get("inputSchema")
            props = schema.get("properties") if isinstance(schema, dict) else None
            if not isinstance(props, dict):
                raise PolicyError(f"Tool {tool_name!r} returned an invalid inputSchema")
            if tool_name != "workspace_list" and "workspace_id" not in props:
                raise PolicyError(
                    f"Tool {tool_name!r} does not declare workspace_id scoping in tools/list"
                )
            if tool_name in ("contact_bulk_upsert", "company_bulk_upsert"):
                if "items" not in props or "request_id" not in props:
                    raise PolicyError(
                        f"Tool {tool_name!r} schema is missing required batch fields (items/request_id)"
                    )
            if tool_name in ("contact_export", "company_export"):
                if "after_id" not in props or "limit" not in props:
                    raise PolicyError(
                        f"Tool {tool_name!r} schema is missing required pagination fields (after_id/limit)"
                    )

        # 2. Confirm workspace authorization and display name via workspace_list when advertised.
        workspace_name: str | None = None
        if "workspace_list" in tool_catalog:
            ws_resp = self.call_tool("workspace_list")
            items = ws_resp.get("items")
            if not isinstance(items, list):
                raise PolicyError("Malformed workspace_list response from Harksome")
            matched_ws = None
            for item in items:
                if isinstance(item, dict) and try_parse_uuid(item.get("id")) == target_ws:
                    matched_ws = item
                    break
            if matched_ws is None:
                raise PolicyError(
                    f"Workspace {target_ws} is not in this agent's authorized workspace_list"
                )
            raw_ws_name = matched_ws.get("name")
            if isinstance(raw_ws_name, str) and raw_ws_name.strip():
                workspace_name = raw_ws_name.strip()
        if expect_workspace_name is not None:
            if workspace_name != expect_workspace_name.strip():
                raise PolicyError(
                    f"Workspace name mismatch: expected {expect_workspace_name.strip()!r}, "
                    f"server reported {workspace_name!r}"
                )

        # 3. Confirm scoped agent identity in target workspace.
        identity = self.call_tool("identity", workspace_id=target_ws)
        if not isinstance(identity, dict):
            raise PolicyError("Malformed identity response from Harksome")
        if identity.get("human") is True:
            raise PolicyError("Refusing owner/human identity; configure an agent token only")
        if identity.get("enabled") is False:
            raise AuthError("Agent identity is disabled on the Harksome server")
        for sharing_key in (
            "hosted_model",
            "model_sharing",
            "shared_model",
            "credential_sharing",
            "shared_credentials",
        ):
            flag_val = identity.get(sharing_key)
            if flag_val not in (None, False, "", "none", "disabled", "off"):
                raise PolicyError(f"Refusing service reporting {sharing_key}")

        agent_name = identity.get("agent")
        if not isinstance(agent_name, str) or not agent_name.strip():
            raise PolicyError("Identity response missing valid agent name")
        actual_agent_id = parse_uuid(identity.get("id"), "identity id")
        actual_ws_id = parse_uuid(identity.get("workspace_id"), "identity workspace_id")
        if actual_ws_id != target_ws:
            raise PolicyError(
                f"Workspace ID mismatch: expected {target_ws}, server reported {actual_ws_id}"
            )
        if expected_agent_id is not None and actual_agent_id != expected_agent_id:
            raise PolicyError(
                f"Agent ID mismatch: expected {expected_agent_id}, server reported {actual_agent_id}"
            )

        external_delivery = identity.get("external_delivery")
        transport = identity.get("transport")
        if not isinstance(external_delivery, bool):
            raise PolicyError("Refusing service with missing or non-boolean external_delivery")
        if external_delivery:
            if transport != "restricted":
                raise PolicyError(
                    f"Refusing unverified live transport {transport!r} with external_delivery=True"
                )
            resolved_transport = "restricted"
        else:
            if transport not in (None, "simulation"):
                raise PolicyError(
                    f"Refusing inconsistent transport {transport!r} with external_delivery=False"
                )
            resolved_transport = "simulation"

        id_can_write = identity.get("can_write")
        if id_can_write is not None and not isinstance(id_can_write, bool):
            raise PolicyError("Refusing non-boolean identity can_write")

        # 4. Confirm live workspace capabilities, subscription status, and catalog access.
        caps = self.call_tool("capabilities", workspace_id=target_ws)
        if not isinstance(caps, dict):
            raise PolicyError("Malformed capabilities response from Harksome")
        caps_ws = parse_uuid(caps.get("workspace_id"), "capabilities workspace_id")
        if caps_ws != target_ws:
            raise PolicyError(
                f"Capabilities workspace mismatch: expected {target_ws}, server reported {caps_ws}"
            )
        caps_catalog = caps.get("catalog")
        if not isinstance(caps_catalog, list) or not all(isinstance(x, str) for x in caps_catalog):
            raise PolicyError("Malformed capabilities catalog from Harksome")
        missing_in_caps = [t for t in required_tools if t not in caps_catalog]
        if missing_in_caps:
            raise PolicyError(
                "Destination workspace connection does not expose required tool(s) in capabilities: "
                + ", ".join(sorted(missing_in_caps))
            )

        subscription_active = caps.get("subscription_active")
        connection_read_only = bool(caps.get("connection_read_only", False))
        caps_can_write = caps.get("can_write")
        if not isinstance(subscription_active, bool):
            raise PolicyError("Capabilities response missing boolean subscription_active")
        if not isinstance(caps_can_write, bool):
            raise PolicyError("Capabilities response missing boolean can_write")

        if require_write:
            if connection_read_only:
                raise PolicyError("Refusing write: this MCP connection is read-only")
            if not subscription_active:
                raise PolicyError("Refusing write: workspace subscription is not active")
            if not caps_can_write or id_can_write is False:
                raise PolicyError("Refusing write: agent lacks write access in destination workspace")
            if external_delivery and not allow_restricted_live:
                raise PolicyError(
                    "Refusing write to a restricted-live workspace (external_delivery=true) "
                    "without explicit --allow-restricted-live confirmation"
                )

        return {
            "destination": self.url,
            "workspace_id": target_ws,
            "workspace_name": workspace_name,
            "agent_id": actual_agent_id,
            "agent_name": agent_name.strip(),
            "transport": resolved_transport,
            "external_delivery": external_delivery,
            "can_write": bool(caps_can_write and id_can_write is not False),
            "subscription_active": subscription_active,
            "connection_read_only": connection_read_only,
            "verified_tools": sorted(set(required_tools)),
        }

    def export_contacts(
        self,
        *,
        workspace_id: str,
        page_size: int = DEFAULT_EXPORT_PAGE_SIZE,
        query: str | None = None,
        suppressed: bool | None = None,
        updated_since: str | None = None,
        include_aliases: bool = False,
        include_details: bool = True,
        max_pages: int = DEFAULT_MAX_EXPORT_PAGES,
    ) -> dict[str, Any]:
        if not (1 <= page_size <= MAX_EXPORT_LIMIT):
            raise ValidationError(f"page_size must be between 1 and {MAX_EXPORT_LIMIT}")
        if max_pages < 1:
            raise ValidationError("max_pages must be >= 1")

        contacts: list[dict[str, Any]] = []
        seen_ids: set[str] = set()
        after_id: str | None = None
        pages = 0

        while True:
            if pages >= max_pages:
                raise PolicyError(
                    f"contact_export exceeded --max-pages ({max_pages}); refusing truncated export"
                )
            args: dict[str, Any] = {
                "limit": page_size,
                "include_aliases": include_aliases,
                "include_details": include_details,
            }
            if after_id is not None:
                args["after_id"] = after_id
            if query:
                args["query"] = query
            if suppressed is not None:
                args["suppressed"] = suppressed
            if updated_since:
                args["updated_since"] = updated_since

            page = self.call_tool("contact_export", args, workspace_id=workspace_id)
            pages += 1
            batch = page.get("contacts")
            if not isinstance(batch, list):
                raise CustomerDataError("Malformed contact_export response: missing contacts list")
            for row in batch:
                if not isinstance(row, dict):
                    raise CustomerDataError("Malformed contact entry in contact_export")
                cid = parse_uuid(row.get("id"), "exported contact id")
                if cid in seen_ids:
                    raise PolicyError(f"Duplicate contact id {cid} encountered while paginating contact_export")
                seen_ids.add(cid)
                contacts.append(row)

            has_more = bool(page.get("has_more"))
            next_after = page.get("after_id")
            if not batch or not has_more:
                break
            if not isinstance(next_after, str):
                raise PolicyError("contact_export reported has_more=true without a valid after_id")
            next_after_uuid = parse_uuid(next_after, "contact_export after_id")
            if after_id is not None and next_after_uuid <= after_id:
                raise PolicyError("contact_export cursor failed to advance monotonically")
            after_id = next_after_uuid

        return {"contacts": contacts, "pages": pages, "count": len(contacts)}

    def export_companies(
        self,
        *,
        workspace_id: str,
        page_size: int = DEFAULT_EXPORT_PAGE_SIZE,
        query: str | None = None,
        stage: str | None = None,
        updated_since: str | None = None,
        max_pages: int = DEFAULT_MAX_EXPORT_PAGES,
    ) -> dict[str, Any]:
        if not (1 <= page_size <= MAX_EXPORT_LIMIT):
            raise ValidationError(f"page_size must be between 1 and {MAX_EXPORT_LIMIT}")
        if max_pages < 1:
            raise ValidationError("max_pages must be >= 1")

        companies: list[dict[str, Any]] = []
        seen_ids: set[str] = set()
        after_id: str | None = None
        pages = 0

        while True:
            if pages >= max_pages:
                raise PolicyError(
                    f"company_export exceeded --max-pages ({max_pages}); refusing truncated export"
                )
            args: dict[str, Any] = {"limit": page_size}
            if after_id is not None:
                args["after_id"] = after_id
            if query:
                args["query"] = query
            if stage:
                args["stage"] = stage
            if updated_since:
                args["updated_since"] = updated_since

            page = self.call_tool("company_export", args, workspace_id=workspace_id)
            pages += 1
            batch = page.get("companies")
            if not isinstance(batch, list):
                raise CustomerDataError("Malformed company_export response: missing companies list")
            for row in batch:
                if not isinstance(row, dict):
                    raise CustomerDataError("Malformed company entry in company_export")
                cid = parse_uuid(row.get("id"), "exported company id")
                if cid in seen_ids:
                    raise PolicyError(f"Duplicate company id {cid} encountered while paginating company_export")
                seen_ids.add(cid)
                companies.append(row)

            has_more = bool(page.get("has_more"))
            next_after = page.get("after_id")
            if not batch or not has_more:
                break
            if not isinstance(next_after, str):
                raise PolicyError("company_export reported has_more=true without a valid after_id")
            next_after_uuid = parse_uuid(next_after, "company_export after_id")
            if after_id is not None and next_after_uuid <= after_id:
                raise PolicyError("company_export cursor failed to advance monotonically")
            after_id = next_after_uuid

        return {"companies": companies, "pages": pages, "count": len(companies)}


def _extract_tool_error(result: dict[str, Any], token: str) -> str:
    sc = result.get("structuredContent")
    if isinstance(sc, dict) and isinstance(sc.get("error"), str):
        return redact_secrets(sc["error"], [token])
    content = result.get("content")
    if isinstance(content, list) and content:
        first = content[0]
        if isinstance(first, dict) and isinstance(first.get("text"), str):
            text = first["text"].strip()
            with contextlib.suppress(json.JSONDecodeError):
                parsed = json.loads(text)
                if isinstance(parsed, dict) and isinstance(parsed.get("error"), str):
                    return redact_secrets(parsed["error"], [token])
            return redact_secrets(text[:300], [token])
    return "tool error"


# ---------------------------------------------------------------------------
# CSV Reading, Header Mapping, and Serialization
# ---------------------------------------------------------------------------


def read_csv_file(path: Path | str) -> tuple[list[str], list[tuple[int, dict[str, str], list[str]]]]:
    """Read a UTF-8 (with optional BOM) CSV file, preserving line numbers and flagging duplicate headers."""
    file_path = Path(path)
    if not file_path.is_file():
        raise ValidationError(f"CSV file not found: {file_path}")
    raw_text = file_path.read_text(encoding="utf-8-sig")
    if not raw_text.strip():
        raise ValidationError(f"CSV file is empty: {file_path}")

    reader = csv.reader(io.StringIO(raw_text, newline=""))
    try:
        raw_headers = next(reader)
    except StopIteration as exc:
        raise ValidationError(f"CSV file has no header row: {file_path}") from exc

    headers = [h.strip() for h in raw_headers]
    if not headers or all(not h for h in headers):
        raise ValidationError(f"CSV file has blank header row: {file_path}")

    seen_headers: set[str] = set()
    duplicates: list[str] = []
    for h in headers:
        if not h:
            raise ValidationError(f"CSV file {file_path} contains an empty column header")
        key = h.lower()
        if key in seen_headers:
            duplicates.append(h)
        seen_headers.add(key)
    if duplicates:
        raise ValidationError(
            f"CSV file {file_path} contains duplicate column header(s): "
            + ", ".join(sorted(set(duplicates)))
        )

    rows: list[tuple[int, dict[str, str], list[str]]] = []
    for line_no, raw_row in enumerate(reader, start=2):
        if not raw_row or all(not cell.strip() for cell in raw_row):
            continue
        row_warnings: list[str] = []
        if len(raw_row) > len(headers):
            extra_count = len(raw_row) - len(headers)
            row_warnings.append(
                f"Row has {extra_count} extra column value(s) beyond the header; extra cells ignored"
            )
            raw_row = raw_row[: len(headers)]
        elif len(raw_row) < len(headers):
            raw_row = raw_row + [""] * (len(headers) - len(raw_row))
        rows.append((line_no, dict(zip(headers, raw_row)), row_warnings))
    return headers, rows


def parse_cli_mapping_overrides(items: list[str] | None, *, allowed_targets: frozenset[str], entity: str) -> dict[str, str]:
    overrides: dict[str, str] = {}
    for entry in items or []:
        if "=" not in entry:
            raise ValidationError(f"Invalid {entity} mapping override {entry!r}; expected HEADER=FIELD")
        src, dst = entry.split("=", 1)
        src = src.strip()
        dst = dst.strip().lower()
        if not src or dst not in allowed_targets:
            raise ValidationError(
                f"Invalid {entity} mapping target {dst!r} for column {src!r}; "
                f"allowed targets: {', '.join(sorted(allowed_targets))}"
            )
        overrides[src] = dst
    return overrides


def load_mapping_file(path: Path | str | None) -> tuple[dict[str, str], dict[str, str]]:
    if path is None:
        return {}, {}
    mapping_path = Path(path)
    if not mapping_path.is_file():
        raise ValidationError(f"Mapping file not found: {mapping_path}")
    try:
        data = json.loads(mapping_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise ValidationError(f"Invalid JSON in mapping file {mapping_path}: {exc}") from exc
    if not isinstance(data, dict):
        raise ValidationError("Mapping file must be a JSON object with optional 'contacts' and 'companies' maps")

    unknown_top = set(data.keys()) - {"contacts", "companies"}
    if unknown_top:
        raise ValidationError(f"Unknown top-level key(s) in mapping file: {', '.join(sorted(unknown_top))}")

    contact_map: dict[str, str] = {}
    company_map: dict[str, str] = {}
    for section, allowed, dest in (
        ("contacts", CONTACT_CANONICAL_FIELDS, contact_map),
        ("companies", COMPANY_CANONICAL_FIELDS, company_map),
    ):
        raw_section = data.get(section)
        if raw_section is None:
            continue
        if not isinstance(raw_section, dict):
            raise ValidationError(f"Mapping section {section!r} must be an object")
        for col, target in raw_section.items():
            if not isinstance(col, str) or not isinstance(target, str):
                raise ValidationError(f"Mapping entries in {section!r} must map string headers to string fields")
            target_norm = target.strip().lower()
            if target_norm not in allowed:
                raise ValidationError(
                    f"Unsupported {section} mapping target {target_norm!r} for header {col!r}"
                )
            dest[col.strip()] = target_norm
    return contact_map, company_map


def _detect_bare_id_role(
    header: str,
    rows: list[tuple[int, dict[str, str], list[str]]],
    all_tokens: set[str],
    export_marker_tokens: frozenset[str],
) -> tuple[str, str | None]:
    """Determine whether a column named `id` holds Harksome UUIDs or external CRM IDs."""
    non_empty = [row[header].strip() for _, row, _ in rows if row.get(header, "").strip()]
    if not non_empty:
        return "id", None
    uuid_count = sum(1 for val in non_empty if try_parse_uuid(val) is not None)
    if uuid_count == len(non_empty):
        return "id", None
    if uuid_count == 0 and not (all_tokens & export_marker_tokens):
        return (
            "external_id",
            f"Column {header!r} contains non-UUID values; mapped to external_id instead of Harksome UUID id",
        )
    return "id", None


def resolve_headers(
    headers: list[str],
    rows: list[tuple[int, dict[str, str], list[str]]],
    *,
    aliases: dict[str, str],
    export_metadata_tokens: frozenset[str],
    overrides: dict[str, str],
    entity: str,
) -> dict[str, Any]:
    """Resolve CSV headers into canonical targets, metadata, consent columns, and unmapped columns."""
    norm_overrides = {normalize_header_token(k): (k, v) for k, v in overrides.items()}
    all_tokens = {normalize_header_token(h) for h in headers}

    mapped: dict[str, str] = {}
    export_metadata: list[str] = []
    consent_columns: list[str] = []
    suppression_columns: list[str] = []
    unmapped: list[str] = []
    notes: list[str] = []

    for header in headers:
        token = normalize_header_token(header)
        target: str | None = None
        if header in overrides:
            target = overrides[header]
        elif token in norm_overrides:
            target = norm_overrides[token][1]
        elif token == "id":
            target, id_note = _detect_bare_id_role(header, rows, all_tokens, export_metadata_tokens)
            if id_note:
                notes.append(id_note)
        elif token in aliases:
            target = aliases[token]
        elif token in export_metadata_tokens:
            export_metadata.append(header)
            continue

        if target is None:
            unmapped.append(header)
        elif target == "ignore":
            export_metadata.append(header)
        else:
            mapped[header] = target
            if target == "marketing_consent":
                consent_columns.append(header)
            elif target == "suppressed":
                suppression_columns.append(header)

    # Detect conflicting overrides that map two columns to the same single-valued field.
    multi_allowed = {"suppressed", "marketing_consent", "notes"}
    by_target: dict[str, list[str]] = {}
    for col, target in mapped.items():
        by_target.setdefault(target, []).append(col)
    for target, cols in by_target.items():
        if len(cols) > 1 and target not in multi_allowed:
            notes.append(
                f"Multiple {entity} columns mapped to {target!r} ({', '.join(cols)}); "
                "first non-empty value per row is used"
            )

    if consent_columns:
        notes.append(
            f"Marketing consent column(s) ({', '.join(consent_columns)}) will NEVER mark "
            "marketing opt-in consent automatically; explicit opt-out/unsubscribe values still "
            "set protective suppression=true"
        )

    return {
        "headers": headers,
        "mapped": mapped,
        "export_metadata": export_metadata,
        "consent_columns": consent_columns,
        "suppression_columns": suppression_columns,
        "unmapped": unmapped,
        "notes": notes,
    }


def _first_mapped(row: dict[str, str], mapped: dict[str, str], target: str) -> str:
    for col, t in mapped.items():
        if t == target:
            val = row.get(col, "").strip()
            if val:
                return val
    return ""


def _all_mapped(row: dict[str, str], mapped: dict[str, str], target: str) -> list[tuple[str, str]]:
    out: list[tuple[str, str]] = []
    for col, t in mapped.items():
        if t == target:
            val = row.get(col, "").strip()
            if val:
                out.append((col, val))
    return out


def _check_text_field(
    value: str,
    label: str,
    max_bytes: int,
    *,
    allow_multiline: bool = False,
) -> str | None:
    if _has_forbidden_control_chars(value, allow_multiline=allow_multiline):
        return f"{label} contains forbidden control characters"
    if utf8_len(value) > max_bytes:
        return f"{label} exceeds {max_bytes} UTF-8 bytes ({utf8_len(value)} bytes)"
    return None


# ---------------------------------------------------------------------------
# Preflight & Normalization (Contacts and Companies)
# ---------------------------------------------------------------------------


def preflight_contacts_csv(
    path: Path | str,
    *,
    source: str = DEFAULT_SOURCE,
    overrides: dict[str, str] | None = None,
    append_extra_to_notes: bool = False,
) -> dict[str, Any]:
    """Parse, map, validate, and deduplicate a contacts CSV offline."""
    src_err = _check_text_field(source.strip(), "source", MAX_SOURCE_BYTES)
    if not source.strip() or src_err:
        raise ValidationError(src_err or "source cannot be empty")
    default_source = source.strip()

    headers, raw_rows = read_csv_file(path)
    mapping = resolve_headers(
        headers,
        raw_rows,
        aliases=CONTACT_HEADER_ALIASES,
        export_metadata_tokens=CONTACT_EXPORT_METADATA_TOKENS,
        overrides=overrides or {},
        entity="contact",
    )
    mapped = mapping["mapped"]
    unmapped_set = set(mapping["unmapped"])

    rows_out: list[dict[str, Any]] = []
    errors: list[dict[str, Any]] = []
    warnings: list[dict[str, Any]] = []
    alias_export_rows_skipped = 0

    is_alias_header = next(
        (h for h in headers if normalize_header_token(h) == "is_alias"),
        None,
    )

    for line_no, raw_row, csv_warns in raw_rows:
        row_errors: list[str] = []
        row_warnings: list[str] = list(csv_warns)

        # Skip merged duplicate rows when re-importing an --include-aliases Harksome export.
        if is_alias_header and raw_row.get(is_alias_header, "").strip().lower() in ("true", "1", "yes"):
            alias_export_rows_skipped += 1
            warnings.append({
                "row": line_no,
                "code": "export_alias_skipped",
                "message": "Skipped merged alias row (is_alias=true) from export; canonical contact handles identity",
            })
            continue

        raw_id = _first_mapped(raw_row, mapped, "id")
        contact_id: str | None = None
        if raw_id:
            try:
                contact_id = parse_uuid(raw_id, "id")
            except ValidationError as exc:
                row_errors.append(str(exc))

        external_id = _first_mapped(raw_row, mapped, "external_id") or None
        if external_id:
            err = _check_text_field(external_id, "external_id", MAX_EXTERNAL_ID_BYTES)
            if err:
                row_errors.append(err)

        row_source = _first_mapped(raw_row, mapped, "source") or default_source
        err = _check_text_field(row_source, "source", MAX_SOURCE_BYTES)
        if err:
            row_errors.append(err)

        name = _first_mapped(raw_row, mapped, "name")
        if not name:
            parts = [
                _first_mapped(raw_row, mapped, "first_name"),
                _first_mapped(raw_row, mapped, "middle_name"),
                _first_mapped(raw_row, mapped, "last_name"),
            ]
            name = " ".join(p for p in parts if p).strip()
        if name:
            err = _check_text_field(name, "name", MAX_CONTACT_NAME_BYTES)
            if err:
                row_errors.append(err)

        raw_email = _first_mapped(raw_row, mapped, "email")
        normalized_email: str | None = None
        missing_email = False
        derived_placeholder_email: str | None = None
        if raw_email:
            try:
                normalized_email = normalize_email(raw_email)
                if is_missing_email(normalized_email):
                    missing_email = True
            except ValidationError as exc:
                row_errors.append(f"{exc}: {raw_email!r}")
        else:
            missing_email = True
            if external_id and not contact_id:
                derived_placeholder_email = derive_missing_email_placeholder(row_source, external_id)

        if not normalized_email and not contact_id and not external_id:
            row_errors.append(
                "Contact row requires an email, Harksome id, or external_id"
            )

        company = _first_mapped(raw_row, mapped, "company") or None
        if company:
            err = _check_text_field(company, "company", MAX_CONTACT_COMPANY_BYTES)
            if err:
                row_errors.append(err)

        raw_company_domain = _first_mapped(raw_row, mapped, "company_domain")
        company_domain: str | None = None
        if raw_company_domain:
            try:
                company_domain, _ = normalize_domain(raw_company_domain)
            except ValidationError:
                row_warnings.append(
                    f"Ignoring unrecognized company_domain {raw_company_domain!r} for linking"
                )

        company_external_id = _first_mapped(raw_row, mapped, "company_external_id") or None

        note_parts = [val for _, val in _all_mapped(raw_row, mapped, "notes")]
        if append_extra_to_notes:
            for col in headers:
                if col not in unmapped_set:
                    continue
                val = raw_row.get(col, "").strip()
                if not val:
                    continue
                tok = normalize_header_token(col)
                label = CONTACT_CONTEXT_COLUMN_LABELS.get(tok)
                if label:
                    note_parts.append(f"{label}: {val}")
        notes = "\n".join(note_parts).strip() or None
        if notes:
            err = _check_text_field(notes, "notes", MAX_NOTES_BYTES, allow_multiline=True)
            if err:
                row_errors.append(err)

        # Protective suppression parsing (never clears suppression).
        explicit_suppressed = False
        suppression_reasons: list[str] = []
        for col, val in _all_mapped(raw_row, mapped, "suppressed"):
            low = val.lower()
            if low in _SUPPRESS_TRUE_VALUES:
                explicit_suppressed = True
                suppression_reasons.append(f"{col}={val}")
            elif low in _SUPPRESS_FALSE_VALUES:
                pass
            else:
                row_errors.append(
                    f"Ambiguous suppression/opt-out value {val!r} in column {col!r}; "
                    "use true/false or explicit opt-out terms"
                )

        # Marketing consent columns: NEVER mark opt-in consent; enforce explicit opt-out as suppression.
        consent_values_ignored: list[str] = []
        consent_optout_enforced = False
        for col, val in _all_mapped(raw_row, mapped, "marketing_consent"):
            low = val.lower()
            if low in _CONSENT_OPTOUT_VALUES:
                explicit_suppressed = True
                consent_optout_enforced = True
                suppression_reasons.append(f"{col}={val}")
            elif low in _CONSENT_NEUTRAL_VALUES:
                pass
            else:
                consent_values_ignored.append(f"{col}={val}")

        if consent_values_ignored:
            row_warnings.append(
                "Marketing consent value(s) ignored (never auto-opted-in): "
                + ", ".join(consent_values_ignored)
            )

        if missing_email:
            suppression_reasons.append("missing_email")
            if derived_placeholder_email:
                row_warnings.append(
                    f"No email provided; Harksome will create suppressed with placeholder "
                    f"{derived_placeholder_email}"
                )
            elif normalized_email:
                row_warnings.append(
                    f"Missing-email placeholder {normalized_email} will remain suppressed"
                )

        # Build strict MCP item payload for contact_bulk_upsert.
        # Only pass explicit `suppressed: true` when requested by an opt-out/suppression column;
        # missing-email rows without an opt-out flag are still created suppressed by the server
        # while preserving missing-email-only provenance.
        item: dict[str, Any] = {}
        if external_id:
            item["external_id"] = external_id
        if contact_id:
            item["id"] = contact_id
        if normalized_email:
            item["email"] = normalized_email
        if row_source != default_source:
            item["source"] = row_source
        if name:
            item["name"] = name
        if company:
            item["company"] = company
        if notes:
            item["notes"] = notes
        if explicit_suppressed:
            item["suppressed"] = True

        # Identity key for intra-CSV dedup.
        lookup_email = normalized_email or derived_placeholder_email
        identity_key: str | None = None
        if contact_id:
            identity_key = f"id:{contact_id}"
        elif lookup_email:
            identity_key = f"email:{lookup_email}"
        elif external_id:
            identity_key = f"ext:{row_source.lower()}:{external_id}"

        entry = {
            "row": line_no,
            "identity_key": identity_key,
            "lookup_email": lookup_email,
            "source": row_source,
            "missing_email": missing_email,
            "derived_placeholder_email": derived_placeholder_email,
            "company_domain": company_domain,
            "company_external_id": company_external_id,
            "suppression_reasons": suppression_reasons,
            "consent_ignored": bool(consent_values_ignored),
            "consent_optout_enforced": consent_optout_enforced,
            "item": item,
            "errors": row_errors,
            "warnings": row_warnings,
        }
        rows_out.append(entry)
        for msg in row_errors:
            errors.append({"row": line_no, "code": "validation_error", "message": msg})
        for msg in row_warnings:
            warnings.append({"row": line_no, "code": "row_warning", "message": msg})

    # Intra-CSV deduplication & conflict detection.
    deduped, dedup_info, dedup_errors, dedup_warnings = _deduplicate_contacts(rows_out)
    errors.extend(dedup_errors)
    warnings.extend(dedup_warnings)

    return {
        "file": str(path),
        "default_source": default_source,
        "mapping": mapping,
        "input_rows": len(raw_rows),
        "alias_export_rows_skipped": alias_export_rows_skipped,
        "rows": deduped,
        "deduplication": dedup_info,
        "summary": {
            "input_rows": len(raw_rows),
            "valid_rows": sum(1 for r in deduped if not r["errors"]),
            "error_rows": sum(1 for r in deduped if r["errors"]),
            "missing_email_rows": sum(1 for r in deduped if r["missing_email"]),
            "suppressed_rows": sum(
                1 for r in deduped if r["item"].get("suppressed") is True or r["missing_email"]
            ),
            "marketing_consent_ignored_rows": sum(1 for r in deduped if r.get("consent_ignored")),
            "marketing_consent_optout_enforced_rows": sum(
                1 for r in deduped if r.get("consent_optout_enforced")
            ),
            "exact_duplicates_collapsed": dedup_info["exact_duplicates_collapsed"],
            "conflicting_duplicates": dedup_info["conflicting_duplicates"],
        },
        "errors": errors,
        "warnings": warnings,
    }


def _deduplicate_contacts(
    rows: list[dict[str, Any]],
) -> tuple[list[dict[str, Any]], dict[str, Any], list[dict[str, Any]], list[dict[str, Any]]]:
    seen: dict[str, dict[str, Any]] = {}
    out: list[dict[str, Any]] = []
    exact_collapsed = 0
    conflicts: list[dict[str, Any]] = []
    errors: list[dict[str, Any]] = []
    warnings: list[dict[str, Any]] = []

    for entry in rows:
        key = entry["identity_key"]
        if key is None or entry["errors"]:
            out.append(entry)
            continue
        if key not in seen:
            seen[key] = entry
            out.append(entry)
            continue

        prev = seen[key]
        if prev["item"] == entry["item"]:
            exact_collapsed += 1
            warnings.append({
                "row": entry["row"],
                "code": "exact_duplicate_collapsed",
                "message": f"Duplicate contact row matches row {prev['row']} ({key}); collapsed",
            })
            continue

        # Check which fields disagree.
        diffs: list[str] = []
        for field in ("name", "email", "company", "notes", "external_id", "id", "source"):
            a = prev["item"].get(field)
            b = entry["item"].get(field)
            if a and b and a != b:
                diffs.append(field)
        if not diffs:
            # Complementary non-conflicting duplicate: merge blank fields + protective suppression.
            merged = dict(prev["item"])
            for field in ("name", "email", "company", "notes", "external_id", "id", "source"):
                if not merged.get(field) and entry["item"].get(field):
                    merged[field] = entry["item"][field]
            if entry["item"].get("suppressed") is True:
                merged["suppressed"] = True
            prev["consent_ignored"] = bool(prev.get("consent_ignored") or entry.get("consent_ignored"))
            prev["consent_optout_enforced"] = bool(
                prev.get("consent_optout_enforced") or entry.get("consent_optout_enforced")
            )
            prev["item"] = merged
            exact_collapsed += 1
            warnings.append({
                "row": entry["row"],
                "code": "complementary_duplicate_merged",
                "message": (
                    f"Duplicate contact row {entry['row']} merged non-conflicting fields into "
                    f"row {prev['row']} ({key})"
                ),
            })
        else:
            # Protective suppression must still never be lost even on conflict.
            if entry["item"].get("suppressed") is True:
                prev["item"]["suppressed"] = True
            msg = (
                f"Conflicting duplicate contact for {key} (rows {prev['row']} and {entry['row']}): "
                f"differing field(s) {', '.join(diffs)}"
            )
            entry["errors"].append(msg)
            conflicts.append({
                "identity_key": key,
                "first_row": prev["row"],
                "duplicate_row": entry["row"],
                "differing_fields": diffs,
            })
            errors.append({"row": entry["row"], "code": "duplicate_conflict", "message": msg})
            out.append(entry)

    return (
        out,
        {
            "exact_duplicates_collapsed": exact_collapsed,
            "conflicting_duplicates": len(conflicts),
            "conflicts": conflicts,
        },
        errors,
        warnings,
    )


def _parse_uuid_list(raw: str) -> tuple[list[str], list[str]]:
    trimmed = raw.strip()
    if not trimmed:
        return [], []
    candidates: list[str] = []
    if trimmed.startswith("["):
        try:
            parsed = json.loads(trimmed)
        except json.JSONDecodeError:
            return [], [f"Invalid JSON array for contact_ids: {trimmed!r}"]
        if not isinstance(parsed, list):
            return [], ["contact_ids JSON must be an array of UUIDs"]
        candidates = [str(x).strip() for x in parsed if str(x).strip()]
    else:
        candidates = [part.strip() for part in re.split(r"[;,\s]+", trimmed) if part.strip()]

    uuids: list[str] = []
    seen: set[str] = set()
    errs: list[str] = []
    for cand in candidates:
        parsed_id = try_parse_uuid(cand)
        if parsed_id is None:
            errs.append(f"Invalid contact UUID in contact_ids: {cand!r}")
        elif parsed_id not in seen:
            seen.add(parsed_id)
            uuids.append(parsed_id)
    if len(uuids) > MAX_COMPANY_CONTACTS:
        errs.append(f"At most {MAX_COMPANY_CONTACTS} linked contact_ids per company ({len(uuids)} supplied)")
    return uuids, errs


def _parse_attributes_json(raw: str) -> tuple[list[dict[str, str]], list[str]]:
    trimmed = raw.strip()
    if not trimmed:
        return [], []
    try:
        parsed = json.loads(trimmed)
    except json.JSONDecodeError as exc:
        return [], [f"Invalid attributes JSON: {exc}"]

    pairs: list[tuple[str, str]] = []
    if isinstance(parsed, dict):
        for k, v in sorted(parsed.items()):
            if v is None:
                continue
            val_str = v if isinstance(v, str) else json.dumps(v, sort_keys=True, ensure_ascii=False)
            pairs.append((str(k), val_str))
    elif isinstance(parsed, list):
        for entry in parsed:
            if not isinstance(entry, dict) or "key" not in entry or "value" not in entry:
                return [], ["attributes list entries must be {key, value} objects"]
            v = entry["value"]
            val_str = v if isinstance(v, str) else json.dumps(v, sort_keys=True, ensure_ascii=False)
            pairs.append((str(entry["key"]), val_str))
    else:
        return [], ["attributes_json must be a JSON object or array of {key, value}"]

    attrs: list[dict[str, str]] = []
    errs: list[str] = []
    for k_raw, v_raw in pairs:
        k = k_raw.strip()
        v = v_raw.strip()
        if not v:
            continue
        if not k or utf8_len(k) > MAX_ATTR_KEY_BYTES or _has_forbidden_control_chars(k):
            errs.append(f"Invalid company attribute key {k!r}")
            continue
        if k in RESERVED_COMPANY_ATTRIBUTES:
            errs.append(f"Reserved company attribute key {k!r} cannot be imported via attributes")
            continue
        if utf8_len(v) > MAX_ATTR_VALUE_BYTES or _has_forbidden_control_chars(v, allow_multiline=True):
            errs.append(f"Invalid company attribute value for {k!r} (max {MAX_ATTR_VALUE_BYTES} bytes)")
            continue
        attrs.append({"key": k, "value": v})
    return attrs, errs


def preflight_companies_csv(
    path: Path | str,
    *,
    overrides: dict[str, str] | None = None,
    extra_to_attributes: bool = False,
) -> dict[str, Any]:
    """Parse, map, validate, and deduplicate a companies CSV offline."""
    headers, raw_rows = read_csv_file(path)
    mapping = resolve_headers(
        headers,
        raw_rows,
        aliases=COMPANY_HEADER_ALIASES,
        export_metadata_tokens=COMPANY_EXPORT_METADATA_TOKENS,
        overrides=overrides or {},
        entity="company",
    )
    mapped = mapping["mapped"]
    unmapped_set = set(mapping["unmapped"])

    rows_out: list[dict[str, Any]] = []
    errors: list[dict[str, Any]] = []
    warnings: list[dict[str, Any]] = []

    for line_no, raw_row, csv_warns in raw_rows:
        row_errors: list[str] = []
        row_warnings: list[str] = list(csv_warns)

        raw_id = _first_mapped(raw_row, mapped, "id")
        company_id: str | None = None
        if raw_id:
            try:
                company_id = parse_uuid(raw_id, "id")
            except ValidationError as exc:
                row_errors.append(str(exc))

        external_id = _first_mapped(raw_row, mapped, "external_id") or None
        if external_id:
            err = _check_text_field(external_id, "external_id", MAX_EXTERNAL_ID_BYTES)
            if err:
                row_errors.append(err)

        title = _first_mapped(raw_row, mapped, "title") or None
        if title:
            err = _check_text_field(title, "title", MAX_COMPANY_TITLE_BYTES)
            if err:
                row_errors.append(err)

        raw_domain = _first_mapped(raw_row, mapped, "domain")
        raw_website = _first_mapped(raw_row, mapped, "website")
        domain: str | None = None
        website: str | None = None

        if raw_domain:
            try:
                domain, derived_web = normalize_domain(raw_domain)
                if derived_web and not raw_website:
                    website = derived_web
                    row_warnings.append(
                        f"Normalized domain URL {raw_domain!r} -> domain={domain!r}, website={website!r}"
                    )
            except ValidationError as exc:
                row_errors.append(f"{exc}: {raw_domain!r}")

        if raw_website:
            try:
                website, web_domain = normalize_website(raw_website)
                if not domain and web_domain:
                    domain = web_domain
                    row_warnings.append(f"Derived domain={domain!r} from website {website!r}")
            except ValidationError as exc:
                row_errors.append(f"{exc}: {raw_website!r}")

        if not title and not company_id and not domain:
            row_errors.append("Company row requires a title (or id/domain for update_only)")

        industry = _first_mapped(raw_row, mapped, "industry") or None
        if industry:
            err = _check_text_field(industry, "industry", MAX_INDUSTRY_BYTES)
            if err:
                row_errors.append(err)

        size = _first_mapped(raw_row, mapped, "size") or None
        if size:
            err = _check_text_field(size, "size", MAX_SIZE_BYTES)
            if err:
                row_errors.append(err)

        location = _first_mapped(raw_row, mapped, "location")
        if not location:
            loc_parts = [
                _first_mapped(raw_row, mapped, "city"),
                _first_mapped(raw_row, mapped, "state"),
                _first_mapped(raw_row, mapped, "country"),
            ]
            location = ", ".join(p for p in loc_parts if p)
        location_opt = location or None
        if location_opt:
            err = _check_text_field(location_opt, "location", MAX_LOCATION_BYTES)
            if err:
                row_errors.append(err)

        stage = _first_mapped(raw_row, mapped, "stage") or None
        if stage:
            err = _check_text_field(stage, "stage", MAX_STAGE_BYTES)
            if err:
                row_errors.append(err)

        note_parts = [val for _, val in _all_mapped(raw_row, mapped, "notes")]
        notes = "\n".join(note_parts).strip() or None
        if notes:
            err = _check_text_field(notes, "notes", MAX_NOTES_BYTES, allow_multiline=True)
            if err:
                row_errors.append(err)

        raw_parent = _first_mapped(raw_row, mapped, "parent_id")
        parent_id: str | None = None
        if raw_parent:
            try:
                parent_id = parse_uuid(raw_parent, "parent_id")
            except ValidationError:
                row_errors.append(f"parent_id must be a canonical UUID: {raw_parent!r}")

        raw_contact_ids = _first_mapped(raw_row, mapped, "contact_ids")
        contact_ids, cid_errs = _parse_uuid_list(raw_contact_ids)
        row_errors.extend(cid_errs)

        attrs: list[dict[str, str]] = []
        raw_attrs_json = _first_mapped(raw_row, mapped, "attributes_json")
        if raw_attrs_json:
            parsed_attrs, attr_errs = _parse_attributes_json(raw_attrs_json)
            attrs.extend(parsed_attrs)
            row_errors.extend(attr_errs)

        if extra_to_attributes:
            existing_attr_keys = {a["key"] for a in attrs}
            for col in headers:
                if col not in unmapped_set:
                    continue
                val = raw_row.get(col, "").strip()
                if not val:
                    continue
                attr_key = normalize_header_token(col)
                if not attr_key or attr_key in existing_attr_keys:
                    continue
                if attr_key in RESERVED_COMPANY_ATTRIBUTES:
                    row_warnings.append(
                        f"Skipped reserved company attribute column {col!r} ({attr_key!r})"
                    )
                    continue
                if utf8_len(attr_key) > MAX_ATTR_KEY_BYTES:
                    row_errors.append(f"Extra column key {attr_key!r} exceeds {MAX_ATTR_KEY_BYTES} bytes")
                    continue
                if utf8_len(val) > MAX_ATTR_VALUE_BYTES or _has_forbidden_control_chars(val, allow_multiline=True):
                    row_errors.append(f"Extra column {col!r} value exceeds {MAX_ATTR_VALUE_BYTES} bytes or has control chars")
                    continue
                attrs.append({"key": attr_key, "value": val})
                existing_attr_keys.add(attr_key)

        if len(attrs) > MAX_COMPANY_ATTRS:
            row_errors.append(f"At most {MAX_COMPANY_ATTRS} attributes per company ({len(attrs)} supplied)")

        # Check combined company properties JSON byte ceiling (16 KiB).
        simulated_props: dict[str, str] = {}
        for k, v in (
            ("domain", domain),
            ("website", website),
            ("industry", industry),
            ("size", size),
            ("location", location_opt),
        ):
            if v:
                simulated_props[k] = v
        for a in attrs:
            simulated_props[a["key"]] = a["value"]
        props_bytes = len(json.dumps(simulated_props, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
        if props_bytes > MAX_PROPERTIES_BYTES:
            row_errors.append(
                f"Company properties exceed {MAX_PROPERTIES_BYTES}-byte limit ({props_bytes} bytes)"
            )

        item: dict[str, Any] = {}
        if external_id:
            item["external_id"] = external_id
        if company_id:
            item["id"] = company_id
        if title:
            item["title"] = title
        if stage:
            item["stage"] = stage
        if notes:
            item["notes"] = notes
        if parent_id:
            item["parent_id"] = parent_id
        if domain:
            item["domain"] = domain
        if website:
            item["website"] = website
        if industry:
            item["industry"] = industry
        if size:
            item["size"] = size
        if location_opt:
            item["location"] = location_opt
        if attrs:
            item["attributes"] = attrs
        if contact_ids:
            item["contact_ids"] = contact_ids

        identity_key: str | None = None
        if company_id:
            identity_key = f"id:{company_id}"
        elif domain:
            identity_key = f"domain:{domain}"
        elif title:
            identity_key = f"title:{title.lower()}"

        entry = {
            "row": line_no,
            "identity_key": identity_key,
            "item": item,
            "errors": row_errors,
            "warnings": row_warnings,
        }
        rows_out.append(entry)
        for msg in row_errors:
            errors.append({"row": line_no, "code": "validation_error", "message": msg})
        for msg in row_warnings:
            warnings.append({"row": line_no, "code": "row_warning", "message": msg})

    deduped, dedup_info, dedup_errors, dedup_warnings = _deduplicate_companies(rows_out)
    errors.extend(dedup_errors)
    warnings.extend(dedup_warnings)

    return {
        "file": str(path),
        "mapping": mapping,
        "input_rows": len(raw_rows),
        "rows": deduped,
        "deduplication": dedup_info,
        "summary": {
            "input_rows": len(raw_rows),
            "valid_rows": sum(1 for r in deduped if not r["errors"]),
            "error_rows": sum(1 for r in deduped if r["errors"]),
            "exact_duplicates_collapsed": dedup_info["exact_duplicates_collapsed"],
            "conflicting_duplicates": dedup_info["conflicting_duplicates"],
        },
        "errors": errors,
        "warnings": warnings,
    }


def _deduplicate_companies(
    rows: list[dict[str, Any]],
) -> tuple[list[dict[str, Any]], dict[str, Any], list[dict[str, Any]], list[dict[str, Any]]]:
    seen: dict[str, dict[str, Any]] = {}
    out: list[dict[str, Any]] = []
    exact_collapsed = 0
    conflicts: list[dict[str, Any]] = []
    errors: list[dict[str, Any]] = []
    warnings: list[dict[str, Any]] = []

    for entry in rows:
        key = entry["identity_key"]
        if key is None or entry["errors"]:
            out.append(entry)
            continue
        if key not in seen:
            seen[key] = entry
            out.append(entry)
            continue

        prev = seen[key]
        if prev["item"] == entry["item"]:
            exact_collapsed += 1
            warnings.append({
                "row": entry["row"],
                "code": "exact_duplicate_collapsed",
                "message": f"Duplicate company row matches row {prev['row']} ({key}); collapsed",
            })
            continue

        diffs: list[str] = []
        for field in ("title", "domain", "website", "industry", "size", "location", "stage", "notes", "parent_id"):
            a = prev["item"].get(field)
            b = entry["item"].get(field)
            if a and b and a != b:
                diffs.append(field)
        if not diffs:
            merged = dict(prev["item"])
            for field in (
                "title",
                "domain",
                "website",
                "industry",
                "size",
                "location",
                "stage",
                "notes",
                "parent_id",
                "external_id",
                "id",
            ):
                if not merged.get(field) and entry["item"].get(field):
                    merged[field] = entry["item"][field]
            if entry["item"].get("contact_ids"):
                combined = sorted(set(merged.get("contact_ids", [])) | set(entry["item"]["contact_ids"]))
                if len(combined) <= MAX_COMPANY_CONTACTS:
                    merged["contact_ids"] = combined
            prev["item"] = merged
            exact_collapsed += 1
            warnings.append({
                "row": entry["row"],
                "code": "complementary_duplicate_merged",
                "message": (
                    f"Duplicate company row {entry['row']} merged non-conflicting fields into "
                    f"row {prev['row']} ({key})"
                ),
            })
        else:
            msg = (
                f"Conflicting duplicate company for {key} (rows {prev['row']} and {entry['row']}): "
                f"differing field(s) {', '.join(diffs)}"
            )
            entry["errors"].append(msg)
            conflicts.append({
                "identity_key": key,
                "first_row": prev["row"],
                "duplicate_row": entry["row"],
                "differing_fields": diffs,
            })
            errors.append({"row": entry["row"], "code": "duplicate_conflict", "message": msg})
            out.append(entry)

    return (
        out,
        {
            "exact_duplicates_collapsed": exact_collapsed,
            "conflicting_duplicates": len(conflicts),
            "conflicts": conflicts,
        },
        errors,
        warnings,
    )


# ---------------------------------------------------------------------------
# Cross-File and Live Workspace Reconciliation
# ---------------------------------------------------------------------------


def _company_properties_dict(company: dict[str, Any]) -> dict[str, Any]:
    props = company.get("properties")
    return dict(props) if isinstance(props, dict) else {}


def _build_company_snapshot(company: dict[str, Any]) -> dict[str, Any]:
    props = _company_properties_dict(company)
    return {
        "id": company.get("id"),
        "version": company.get("version"),
        "title": company.get("title", ""),
        "stage": company.get("stage", ""),
        "notes": company.get("notes", ""),
        "parent_id": company.get("parent_id"),
        "properties": props,
        "contact_ids": sorted(company.get("contact_ids") or []),
    }


def _build_contact_snapshot(contact: dict[str, Any]) -> dict[str, Any]:
    return {
        "id": contact.get("id"),
        "version": contact.get("version"),
        "name": contact.get("name", ""),
        "email": contact.get("email", ""),
        "company": contact.get("company", ""),
        "notes": contact.get("notes", ""),
        "suppressed": bool(contact.get("suppressed", False)),
    }


def reconcile_import_plan(
    *,
    contacts_preflight: dict[str, Any] | None,
    companies_preflight: dict[str, Any] | None,
    live_contacts: list[dict[str, Any]] | None = None,
    live_companies: list[dict[str, Any]] | None = None,
    mode: str = "upsert",
    overwrite_fields: bool = False,
    allow_alias_updates: bool = False,
    merge_properties: bool = True,
    merge_contacts: bool = True,
    link_contacts: bool = True,
) -> dict[str, Any]:
    """Reconcile contacts & companies cross-file and optionally against live workspace snapshots."""
    if mode not in _VALID_MODES:
        raise ValidationError(f"Unsupported mode {mode!r}")

    has_live = live_contacts is not None or live_companies is not None

    # Index live contacts (including active merged aliases from contact_export(include_aliases=True)).
    live_contact_by_id: dict[str, dict[str, Any]] = {}
    live_contact_by_email: dict[str, dict[str, Any]] = {}
    live_alias_to_canonical: dict[str, tuple[str, str]] = {}  # dup_id -> (canon_id, dup_email)
    live_alias_email_to_dup: dict[str, tuple[str, str]] = {}  # dup_email -> (dup_id, canon_id)

    for c in live_contacts or []:
        cid = c.get("id")
        if not isinstance(cid, str):
            continue
        live_contact_by_id[cid] = c
        email = (c.get("email") or "").strip().lower()
        if email:
            live_contact_by_email[email] = c
        if c.get("is_alias") and isinstance(c.get("canonical_contact_id"), str):
            canon_id = c["canonical_contact_id"]
            live_alias_to_canonical[cid] = (canon_id, email)
            if email:
                live_alias_email_to_dup[email] = (cid, canon_id)
        for al in c.get("aliases") or []:
            if isinstance(al, dict) and isinstance(al.get("contact_id"), str):
                dup_id = al["contact_id"]
                dup_email = (al.get("email") or "").strip().lower()
                live_alias_to_canonical[dup_id] = (cid, dup_email)
                if dup_email:
                    live_alias_email_to_dup[dup_email] = (dup_id, cid)

    # Index live companies (mirroring src/batch.rs resolution priority).
    live_company_by_id: dict[str, dict[str, Any]] = {}
    live_companies_by_domain: dict[str, list[dict[str, Any]]] = {}
    live_companies_by_title: dict[str, list[dict[str, Any]]] = {}

    for comp in live_companies or []:
        comp_id = comp.get("id")
        if not isinstance(comp_id, str):
            continue
        live_company_by_id[comp_id] = comp
        props = _company_properties_dict(comp)
        dom = (props.get("domain") or "").strip().lower() if isinstance(props.get("domain"), str) else ""
        if dom:
            live_companies_by_domain.setdefault(dom, []).append(comp)
        t = (comp.get("title") or "").strip().lower()
        if t:
            live_companies_by_title.setdefault(t, []).append(comp)

    # Index incoming companies CSV for cross-file contact-to-company linking.
    csv_company_by_ext: dict[str, dict[str, Any]] = {}
    csv_company_by_id: dict[str, dict[str, Any]] = {}
    csv_companies_by_domain: dict[str, list[dict[str, Any]]] = {}
    csv_companies_by_title: dict[str, list[dict[str, Any]]] = {}

    for comp_row in (companies_preflight or {}).get("rows", []):
        if comp_row["errors"]:
            continue
        item = comp_row["item"]
        if item.get("external_id"):
            csv_company_by_ext[item["external_id"]] = comp_row
        if item.get("id"):
            csv_company_by_id[item["id"]] = comp_row
        if item.get("domain"):
            csv_companies_by_domain.setdefault(item["domain"], []).append(comp_row)
        if item.get("title"):
            csv_companies_by_title.setdefault(item["title"].strip().lower(), []).append(comp_row)

    # Reconcile contacts.
    contact_plans: list[dict[str, Any]] = []
    contact_action_counts: dict[str, int] = {}
    cross_links: list[dict[str, Any]] = []
    unmatched_company_refs: list[dict[str, Any]] = []
    ambiguous_company_matches: list[dict[str, Any]] = []
    free_email_domains_skipped = 0

    for row in (contacts_preflight or {}).get("rows", []):
        item = dict(row["item"])
        plan_entry: dict[str, Any] = {
            "row": row["row"],
            "identity_key": row["identity_key"],
            "external_id": item.get("external_id"),
            "email": item.get("email") or row["derived_placeholder_email"],
            "missing_email": row["missing_email"],
            "action": "error" if row["errors"] else ("planned_upsert" if not has_live else "create"),
            "errors": list(row["errors"]),
            "warnings": list(row["warnings"]),
            "item": item,
            "before": None,
            "diff": {},
            "skipped_fields": [],
            "linked_company": None,
        }

        # Cross-file / workspace company link check.
        if not row["errors"]:
            link_info = _match_contact_to_company(
                row,
                csv_company_by_ext=csv_company_by_ext,
                csv_company_by_id=csv_company_by_id,
                csv_companies_by_domain=csv_companies_by_domain,
                csv_companies_by_title=csv_companies_by_title,
                live_company_by_id=live_company_by_id,
                live_companies_by_domain=live_companies_by_domain,
                live_companies_by_title=live_companies_by_title,
            )
            if link_info["status"] == "matched":
                plan_entry["linked_company"] = link_info["target"]
                cross_links.append({
                    "contact_row": row["row"],
                    "contact_identity": row["identity_key"],
                    "match_method": link_info["method"],
                    "company_target": link_info["target"],
                })
                # Fill blank contact.company display text from matched company title.
                matched_title = link_info["target"].get("title")
                if matched_title and not item.get("company"):
                    item["company"] = matched_title
                    plan_entry["item"] = item
                    plan_entry["warnings"].append(
                        f"Populated blank contact company name {matched_title!r} from matched company "
                        f"({link_info['method']})"
                    )
            elif link_info["status"] == "ambiguous":
                ambiguous_company_matches.append({
                    "contact_row": row["row"],
                    "contact_identity": row["identity_key"],
                    "reason": link_info["reason"],
                })
                plan_entry["warnings"].append(link_info["reason"])
            elif link_info["status"] == "unmatched_name":
                unmatched_company_refs.append({
                    "contact_row": row["row"],
                    "company": item.get("company"),
                })
            if link_info.get("free_email_domain"):
                free_email_domains_skipped += 1

        if row["errors"]:
            contact_action_counts["error"] = contact_action_counts.get("error", 0) + 1
            contact_plans.append(plan_entry)
            continue

        if not has_live:
            action = {
                "upsert": "planned_upsert",
                "create_only": "planned_create",
                "update_only": "planned_update",
            }[mode]
            if mode != "update_only" and not item.get("name"):
                plan_entry["action"] = "error"
                plan_entry["errors"].append("Contact name is required when creating contacts")
            else:
                plan_entry["action"] = action
            contact_action_counts[plan_entry["action"]] = contact_action_counts.get(plan_entry["action"], 0) + 1
            contact_plans.append(plan_entry)
            continue

        # Live contact reconciliation mirroring src/batch.rs::process_contact_upsert_row.
        matched_contact: dict[str, Any] | None = None
        aliased_from: str | None = None
        matched_alias_email: str | None = None
        explicit_id = item.get("id")
        lookup_email = row["lookup_email"]

        if explicit_id:
            if explicit_id in live_alias_to_canonical:
                canon_id, dup_email = live_alias_to_canonical[explicit_id]
                aliased_from = explicit_id
                matched_alias_email = dup_email
                matched_contact = live_contact_by_id.get(canon_id)
            else:
                matched_contact = live_contact_by_id.get(explicit_id)
            if matched_contact is None:
                plan_entry["action"] = "error"
                plan_entry["errors"].append(f"Contact id {explicit_id} not found in destination workspace")
                contact_action_counts["error"] = contact_action_counts.get("error", 0) + 1
                contact_plans.append(plan_entry)
                continue
        elif lookup_email:
            if lookup_email in live_alias_email_to_dup:
                dup_id, canon_id = live_alias_email_to_dup[lookup_email]
                aliased_from = dup_id
                matched_alias_email = lookup_email
                matched_contact = live_contact_by_id.get(canon_id)
            elif lookup_email in live_contact_by_email:
                found = live_contact_by_email[lookup_email]
                if found["id"] in live_alias_to_canonical:
                    canon_id, dup_email = live_alias_to_canonical[found["id"]]
                    aliased_from = found["id"]
                    matched_alias_email = dup_email
                    matched_contact = live_contact_by_id.get(canon_id)
                else:
                    matched_contact = found

        if matched_contact is not None:
            before = _build_contact_snapshot(matched_contact)
            plan_entry["before"] = before
            plan_entry["matched_id"] = before["id"]
            if aliased_from:
                plan_entry["aliased_from"] = aliased_from

            if mode == "create_only":
                plan_entry["action"] = "mode_blocked"
                plan_entry["errors"].append("Contact already exists (mode=create_only)")
            else:
                supplied_email = item.get("email")
                if supplied_email:
                    matches_canon = supplied_email == before["email"]
                    matches_alias = matched_alias_email == supplied_email
                    if not (matches_canon or matches_alias):
                        plan_entry["action"] = "email_conflict"
                        plan_entry["errors"].append(
                            f"Cannot overwrite existing contact email {before['email']!r} with {supplied_email!r}"
                        )

                if not plan_entry["errors"]:
                    if aliased_from and not allow_alias_updates:
                        plan_entry["action"] = "alias_conflict"
                        plan_entry["warnings"].append(
                            f"Matched merged alias {aliased_from}; canonical contact {before['id']} "
                            "will remain unchanged unless --allow-alias-updates is enabled"
                        )
                    else:
                        diff: dict[str, dict[str, Any]] = {}
                        skipped_fields: list[str] = []
                        for field in ("name", "company", "notes"):
                            incoming = item.get(field)
                            existing_val = before.get(field) or ""
                            if incoming and incoming != existing_val:
                                if overwrite_fields or not existing_val.strip():
                                    diff[field] = {"before": existing_val, "after": incoming}
                                else:
                                    skipped_fields.append(field)
                        if item.get("suppressed") is True and not before["suppressed"]:
                            diff["suppressed"] = {"before": False, "after": True}
                        plan_entry["diff"] = diff
                        plan_entry["skipped_fields"] = skipped_fields
                        plan_entry["action"] = "update" if diff else "unchanged"
        else:
            if mode == "update_only":
                plan_entry["action"] = "mode_blocked"
                plan_entry["errors"].append("Contact not found in workspace (mode=update_only)")
            elif not item.get("name"):
                plan_entry["action"] = "error"
                plan_entry["errors"].append("Missing name for new contact")
            else:
                plan_entry["action"] = "create"
                plan_entry["diff"] = {k: {"before": None, "after": v} for k, v in item.items()}

        contact_action_counts[plan_entry["action"]] = contact_action_counts.get(plan_entry["action"], 0) + 1
        contact_plans.append(plan_entry)

    # Reconcile companies.
    company_plans: list[dict[str, Any]] = []
    company_action_counts: dict[str, int] = {}

    for row in (companies_preflight or {}).get("rows", []):
        item = dict(row["item"])
        plan_entry = {
            "row": row["row"],
            "identity_key": row["identity_key"],
            "external_id": item.get("external_id"),
            "title": item.get("title"),
            "domain": item.get("domain"),
            "action": "error" if row["errors"] else ("planned_upsert" if not has_live else "create"),
            "errors": list(row["errors"]),
            "warnings": list(row["warnings"]),
            "item": item,
            "before": None,
            "diff": {},
            "matched_contact_rows": [],
        }

        # Collect linked contact rows matching this CSV company.
        if link_contacts and not row["errors"]:
            linked_contact_rows = [
                lnk["contact_row"]
                for lnk in cross_links
                if lnk["company_target"].get("source") == "csv"
                and lnk["company_target"].get("row") == row["row"]
            ]
            plan_entry["matched_contact_rows"] = linked_contact_rows
            existing_cids = set(item.get("contact_ids") or [])
            unmatched_new_contacts = len(linked_contact_rows)
            if has_live:
                by_row = {cp["row"]: cp for cp in contact_plans}
                unmatched_new_contacts = 0
                for c_row in linked_contact_rows:
                    cp = by_row.get(c_row)
                    if cp and cp.get("matched_id"):
                        existing_cids.add(cp["matched_id"])
                    elif cp and not cp["errors"]:
                        unmatched_new_contacts += 1
                if existing_cids:
                    item["contact_ids"] = sorted(existing_cids)[:MAX_COMPANY_CONTACTS]
                    plan_entry["item"] = item
            if len(existing_cids) + unmatched_new_contacts > MAX_COMPANY_CONTACTS:
                plan_entry["warnings"].append(
                    f"Company matches >{MAX_COMPANY_CONTACTS} contacts; contact_ids will be capped at "
                    f"{MAX_COMPANY_CONTACTS} per MCP limit"
                )

        if row["errors"]:
            company_action_counts["error"] = company_action_counts.get("error", 0) + 1
            company_plans.append(plan_entry)
            continue

        if not has_live:
            action = {
                "upsert": "planned_upsert",
                "create_only": "planned_create",
                "update_only": "planned_update",
            }[mode]
            if mode != "update_only" and not item.get("title"):
                plan_entry["action"] = "error"
                plan_entry["errors"].append("Company title is required when creating companies")
            else:
                plan_entry["action"] = action
            company_action_counts[plan_entry["action"]] = company_action_counts.get(plan_entry["action"], 0) + 1
            company_plans.append(plan_entry)
            continue

        # Live company reconciliation mirroring src/batch.rs::process_company_upsert_row.
        matched_company, match_error = _match_live_company(
            item,
            live_company_by_id=live_company_by_id,
            live_companies_by_domain=live_companies_by_domain,
            live_companies_by_title=live_companies_by_title,
        )
        if match_error:
            plan_entry["action"] = match_error[0]
            plan_entry["errors"].append(match_error[1])
            company_action_counts[plan_entry["action"]] = company_action_counts.get(plan_entry["action"], 0) + 1
            company_plans.append(plan_entry)
            continue

        if matched_company is not None:
            before = _build_company_snapshot(matched_company)
            plan_entry["before"] = before
            plan_entry["matched_id"] = before["id"]
            if mode == "create_only":
                plan_entry["action"] = "mode_blocked"
                plan_entry["errors"].append("Company already exists (mode=create_only)")
            else:
                existing_dom = (
                    (before["properties"].get("domain") or "").strip().lower()
                    if isinstance(before["properties"].get("domain"), str)
                    else ""
                )
                incoming_dom = item.get("domain")
                if not item.get("id") and incoming_dom and existing_dom and existing_dom != incoming_dom:
                    plan_entry["action"] = "domain_conflict"
                    plan_entry["errors"].append(
                        f"Refusing to overwrite existing company domain {existing_dom!r} with {incoming_dom!r}; "
                        "provide company id to change domain"
                    )
                else:
                    diff = _compute_company_diff(
                        before,
                        item,
                        merge_properties=merge_properties,
                        merge_contacts=merge_contacts,
                    )
                    plan_entry["diff"] = diff
                    plan_entry["action"] = "update" if diff else "unchanged"
        else:
            if mode == "update_only":
                plan_entry["action"] = "mode_blocked"
                plan_entry["errors"].append("Company not found in workspace (mode=update_only)")
            elif not item.get("title"):
                plan_entry["action"] = "error"
                plan_entry["errors"].append("Missing title for new company")
            else:
                plan_entry["action"] = "create"
                plan_entry["diff"] = {k: {"before": None, "after": v} for k, v in item.items()}

        company_action_counts[plan_entry["action"]] = company_action_counts.get(plan_entry["action"], 0) + 1
        company_plans.append(plan_entry)

    return {
        "live_reconciled": has_live,
        "contacts": {
            "plans": contact_plans,
            "action_counts": contact_action_counts,
        },
        "companies": {
            "plans": company_plans,
            "action_counts": company_action_counts,
        },
        "cross_links": {
            "matched_count": len(cross_links),
            "links": cross_links,
            "unmatched_company_references": unmatched_company_refs,
            "ambiguous_company_matches": ambiguous_company_matches,
            "free_email_domains_skipped": free_email_domains_skipped,
        },
    }


def _match_contact_to_company(
    contact_row: dict[str, Any],
    *,
    csv_company_by_ext: dict[str, dict[str, Any]],
    csv_company_by_id: dict[str, dict[str, Any]],
    csv_companies_by_domain: dict[str, list[dict[str, Any]]],
    csv_companies_by_title: dict[str, list[dict[str, Any]]],
    live_company_by_id: dict[str, dict[str, Any]],
    live_companies_by_domain: dict[str, list[dict[str, Any]]],
    live_companies_by_title: dict[str, list[dict[str, Any]]],
) -> dict[str, Any]:
    item = contact_row["item"]
    free_email_domain = False

    # 1. Explicit company_external_id / company_id.
    comp_ref = contact_row.get("company_external_id")
    if comp_ref:
        if comp_ref in csv_company_by_ext:
            target = csv_company_by_ext[comp_ref]
            return {
                "status": "matched",
                "method": "company_external_id",
                "target": {"source": "csv", "row": target["row"], "title": target["item"].get("title"), "domain": target["item"].get("domain")},
            }
        parsed_uuid = try_parse_uuid(comp_ref)
        if parsed_uuid:
            if parsed_uuid in csv_company_by_id:
                target = csv_company_by_id[parsed_uuid]
                return {
                    "status": "matched",
                    "method": "company_id",
                    "target": {"source": "csv", "row": target["row"], "id": parsed_uuid, "title": target["item"].get("title"), "domain": target["item"].get("domain")},
                }
            if parsed_uuid in live_company_by_id:
                live = live_company_by_id[parsed_uuid]
                return {
                    "status": "matched",
                    "method": "live_company_id",
                    "target": {"source": "live", "id": parsed_uuid, "title": live.get("title"), "domain": _company_properties_dict(live).get("domain")},
                }

    # 2. Corporate domain (company_domain column or non-free email domain).
    candidate_domain = contact_row.get("company_domain")
    if not candidate_domain:
        email_dom = extract_email_domain(item.get("email") or "")
        if email_dom:
            if email_dom in FREE_EMAIL_DOMAINS:
                free_email_domain = True
            else:
                candidate_domain = email_dom

    if candidate_domain:
        csv_matches = csv_companies_by_domain.get(candidate_domain, [])
        if len(csv_matches) == 1:
            target = csv_matches[0]
            return {
                "status": "matched",
                "method": "domain",
                "target": {"source": "csv", "row": target["row"], "title": target["item"].get("title"), "domain": candidate_domain},
            }
        if len(csv_matches) > 1:
            return {
                "status": "ambiguous",
                "reason": f"Ambiguous company match in CSV for domain {candidate_domain!r}",
            }
        live_matches = live_companies_by_domain.get(candidate_domain, [])
        if len(live_matches) == 1:
            live = live_matches[0]
            return {
                "status": "matched",
                "method": "live_domain",
                "target": {"source": "live", "id": live["id"], "title": live.get("title"), "domain": candidate_domain},
            }
        if len(live_matches) > 1:
            return {
                "status": "ambiguous",
                "reason": f"Ambiguous company match in workspace for domain {candidate_domain!r}",
            }

    # 3. Exact case-insensitive company name.
    comp_name = (item.get("company") or "").strip().lower()
    if comp_name:
        csv_matches = csv_companies_by_title.get(comp_name, [])
        if len(csv_matches) == 1:
            target = csv_matches[0]
            return {
                "status": "matched",
                "method": "company_name",
                "target": {"source": "csv", "row": target["row"], "title": target["item"].get("title"), "domain": target["item"].get("domain")},
                "free_email_domain": free_email_domain,
            }
        if len(csv_matches) > 1:
            return {
                "status": "ambiguous",
                "reason": f"Ambiguous company match in CSV for name {item.get('company')!r}",
                "free_email_domain": free_email_domain,
            }
        live_matches = live_companies_by_title.get(comp_name, [])
        if len(live_matches) == 1:
            live = live_matches[0]
            return {
                "status": "matched",
                "method": "live_company_name",
                "target": {"source": "live", "id": live["id"], "title": live.get("title"), "domain": _company_properties_dict(live).get("domain")},
                "free_email_domain": free_email_domain,
            }
        if len(live_matches) > 1:
            return {
                "status": "ambiguous",
                "reason": f"Ambiguous company match in workspace for name {item.get('company')!r}",
                "free_email_domain": free_email_domain,
            }
        return {"status": "unmatched_name", "free_email_domain": free_email_domain}

    return {"status": "none", "free_email_domain": free_email_domain}


def _match_live_company(
    item: dict[str, Any],
    *,
    live_company_by_id: dict[str, dict[str, Any]],
    live_companies_by_domain: dict[str, list[dict[str, Any]]],
    live_companies_by_title: dict[str, list[dict[str, Any]]],
) -> tuple[dict[str, Any] | None, tuple[str, str] | None]:
    explicit_id = item.get("id")
    if explicit_id:
        found = live_company_by_id.get(explicit_id)
        if found is None:
            return None, ("error", f"Company id {explicit_id} not found in destination workspace")
        return found, None

    domain = item.get("domain")
    title = item.get("title")
    title_key = title.strip().lower() if isinstance(title, str) else ""

    if domain:
        by_dom = live_companies_by_domain.get(domain, [])
        if len(by_dom) > 1:
            return None, ("ambiguous_match", f"Ambiguous company match for domain {domain!r}; provide id")
        if len(by_dom) == 1:
            return by_dom[0], None
        if title_key:
            same_title = live_companies_by_title.get(title_key, [])
            domainless = [
                c for c in same_title
                if not (_company_properties_dict(c).get("domain") or "").strip()
            ]
            with_domain = [
                c for c in same_title
                if (_company_properties_dict(c).get("domain") or "").strip()
            ]
            if len(domainless) > 1 or (domainless and with_domain):
                return None, ("ambiguous_match", f"Ambiguous company match for title {title!r}; provide id")
            if len(domainless) == 1:
                return domainless[0], None
        return None, None

    if title_key:
        by_title = live_companies_by_title.get(title_key, [])
        if len(by_title) > 1:
            return None, ("ambiguous_match", f"Ambiguous company match for title {title!r}; provide id")
        if len(by_title) == 1:
            return by_title[0], None

    return None, None


def _compute_company_diff(
    before: dict[str, Any],
    item: dict[str, Any],
    *,
    merge_properties: bool,
    merge_contacts: bool,
) -> dict[str, dict[str, Any]]:
    diff: dict[str, dict[str, Any]] = {}
    for field in ("title", "stage", "notes"):
        incoming = item.get(field)
        existing = before.get(field) or ""
        if incoming and incoming != existing:
            diff[field] = {"before": existing, "after": incoming}
    if "parent_id" in item and item.get("parent_id") != before.get("parent_id"):
        diff["parent_id"] = {"before": before.get("parent_id"), "after": item.get("parent_id")}

    prop_patch: dict[str, Any] = {}
    for field in ("domain", "website", "industry", "size", "location"):
        if item.get(field):
            prop_patch[field] = item[field]
    for attr in item.get("attributes") or []:
        prop_patch[attr["key"]] = attr["value"]
    if prop_patch:
        next_props = dict(before["properties"]) if merge_properties else {}
        next_props.update(prop_patch)
        if next_props != before["properties"]:
            diff["properties"] = {"before": before["properties"], "after": next_props}

    if "contact_ids" in item:
        old_ids = sorted(before.get("contact_ids") or [])
        incoming_ids = list(item.get("contact_ids") or [])
        if merge_contacts:
            next_ids = sorted(set(old_ids) | set(incoming_ids))
        else:
            next_ids = sorted(set(incoming_ids))
        if next_ids != old_ids:
            diff["contact_ids"] = {"before": old_ids, "after": next_ids}

    return diff


# ---------------------------------------------------------------------------
# Bounded Batch Chunking (<= 100 items AND <= 128 KiB /mcp body limit)
# ---------------------------------------------------------------------------


def _measure_mcp_call_bytes(tool_name: str, arguments: dict[str, Any]) -> int:
    envelope = {
        "jsonrpc": "2.0",
        "id": "00000000-0000-4000-8000-000000000000",
        "method": "tools/call",
        "params": {"name": tool_name, "arguments": arguments},
    }
    return len(json.dumps(envelope, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))


def _derive_batch_request_id(
    tool_name: str,
    batch_index: int,
    workspace_id: str | None,
    base_args: dict[str, Any],
    items: list[dict[str, Any]],
    prefix: str | None = None,
) -> str:
    canonical = json.dumps(
        {
            "tool": tool_name,
            "workspace_id": workspace_id,
            "base_args": base_args,
            "items": items,
        },
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=False,
    ).encode("utf-8")
    digest = hashlib.sha256(canonical).hexdigest()[:20]
    short_tool = "contacts" if tool_name == "contact_bulk_upsert" else "companies"
    clean_prefix = (prefix or "harksome-import").strip()
    clean_prefix = re.sub(r"[^A-Za-z0-9._:-]+", "-", clean_prefix).strip("-") or "harksome-import"
    clean_prefix = clean_prefix[:48]
    req_id = f"{clean_prefix}:{short_tool}:{batch_index:04d}:{digest}"
    return req_id[:MAX_REQUEST_ID_BYTES]


def chunk_bulk_operations(
    tool_name: str,
    items: list[dict[str, Any]],
    *,
    base_args: dict[str, Any],
    workspace_id: str | None = None,
    batch_size: int = DEFAULT_BATCH_SIZE,
    max_request_bytes: int = SAFE_MCP_BATCH_BYTES,
    request_prefix: str | None = None,
) -> list[dict[str, Any]]:
    """Split items into bounded MCP bulk calls respecting item count AND /mcp byte size."""
    if not (1 <= batch_size <= MAX_BULK_ITEMS):
        raise ValidationError(f"batch_size must be between 1 and {MAX_BULK_ITEMS}")
    if max_request_bytes > MAX_MCP_REQUEST_BYTES or max_request_bytes < 4_096:
        raise ValidationError(f"max_request_bytes must be between 4096 and {MAX_MCP_REQUEST_BYTES}")
    if not items:
        return []

    batches: list[dict[str, Any]] = []
    current: list[dict[str, Any]] = []

    def _build_args(chunk: list[dict[str, Any]], idx: int, placeholder_req: bool = False) -> dict[str, Any]:
        args = dict(base_args)
        if workspace_id is not None:
            args["workspace_id"] = workspace_id
        args["request_id"] = (
            "x" * 96
            if placeholder_req
            else _derive_batch_request_id(tool_name, idx, workspace_id, base_args, chunk, request_prefix)
        )
        args["items"] = chunk
        return args

    for item in items:
        single_size = _measure_mcp_call_bytes(tool_name, _build_args([item], len(batches), placeholder_req=True))
        if single_size > max_request_bytes:
            raise ValidationError(
                f"Single {tool_name} item serializes to {single_size} bytes, exceeding "
                f"the safe {max_request_bytes}-byte MCP request limit"
            )

        candidate = current + [item]
        cand_size = _measure_mcp_call_bytes(tool_name, _build_args(candidate, len(batches), placeholder_req=True))
        if current and (len(candidate) > batch_size or cand_size > max_request_bytes):
            final_args = _build_args(current, len(batches))
            actual_bytes = _measure_mcp_call_bytes(tool_name, final_args)
            if actual_bytes > MAX_MCP_REQUEST_BYTES:
                raise PolicyError(f"Batch exceeded hard {MAX_MCP_REQUEST_BYTES}-byte MCP ceiling")
            batches.append({
                "batch_index": len(batches),
                "tool": tool_name,
                "request_id": final_args["request_id"],
                "item_count": len(current),
                "request_bytes": actual_bytes,
                "arguments": final_args,
            })
            current = [item]
        else:
            current = candidate

    if current:
        final_args = _build_args(current, len(batches))
        actual_bytes = _measure_mcp_call_bytes(tool_name, final_args)
        if actual_bytes > MAX_MCP_REQUEST_BYTES:
            raise PolicyError(f"Batch exceeded hard {MAX_MCP_REQUEST_BYTES}-byte MCP ceiling")
        batches.append({
            "batch_index": len(batches),
            "tool": tool_name,
            "request_id": final_args["request_id"],
            "item_count": len(current),
            "request_bytes": actual_bytes,
            "arguments": final_args,
        })

    return batches


# ---------------------------------------------------------------------------
# Reversible Dry-Run & Rollback Plan Builder
# ---------------------------------------------------------------------------


def _company_restore_item(
    before: dict[str, Any],
    applied_diff: dict[str, Any],
) -> tuple[dict[str, Any], bool, list[str]]:
    """Construct a compensating company_bulk_upsert item to restore pre-import company fields.

    Returns `(item, merge_properties_flag, notes)`.
    """
    notes: list[str] = []
    item: dict[str, Any] = {
        "id": before["id"],
        "contact_ids": sorted(before.get("contact_ids") or []),
    }
    if before.get("title"):
        item["title"] = before["title"]
    if before.get("stage"):
        item["stage"] = before["stage"]
    elif "stage" in applied_diff:
        notes.append("Prior stage was blank; company_bulk_upsert ignores blank stage unless cleared via record_save")
    if before.get("notes"):
        item["notes"] = before["notes"]
    elif "notes" in applied_diff:
        notes.append("Prior notes were blank; company_bulk_upsert ignores blank notes unless cleared via record_save")
    if "parent_id" in applied_diff:
        item["parent_id"] = before.get("parent_id")

    props = dict(before.get("properties") or {})
    has_reserved = any(k in RESERVED_COMPANY_ATTRIBUTES and k != "domain" for k in props)
    for field in ("domain", "website", "industry", "size", "location"):
        val = props.get(field)
        if isinstance(val, str) and val.strip():
            item[field] = val.strip()

    attrs: list[dict[str, str]] = []
    for k, v in sorted(props.items()):
        if k in ("domain", "website", "industry", "size", "location") or k in RESERVED_COMPANY_ATTRIBUTES:
            continue
        if v is None:
            continue
        val_str = v if isinstance(v, str) else json.dumps(v, sort_keys=True, ensure_ascii=False)
        if val_str.strip() and utf8_len(k) <= MAX_ATTR_KEY_BYTES and utf8_len(val_str) <= MAX_ATTR_VALUE_BYTES:
            attrs.append({"key": k, "value": val_str})
    if attrs:
        item["attributes"] = attrs[:MAX_COMPANY_ATTRS]

    if "properties" in applied_diff and not props:
        notes.append(
            "Pre-existing company had empty properties; company_bulk_upsert does not overwrite properties "
            "when no property keys are present, so clearing added properties requires record_save"
        )

    # If the company had reserved properties (e.g., `twenty_id`), keep merge_properties=True so
    # compensating company_bulk_upsert does not strip preserved historical metadata.
    merge_props = has_reserved
    if has_reserved:
        notes.append(
            "Pre-existing company has reserved historical properties (e.g. twenty*); rollback uses "
            "merge_properties=true to preserve them"
        )
    return item, merge_props, notes


def build_reversal_plan(
    reconciliation: dict[str, Any],
    *,
    execution: dict[str, Any] | None = None,
    ambiguous_batches: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Build a structured, reversible rollback plan from pre-import snapshots and confirmed receipts.

    When `execution` is provided (apply started or completed), only confirmed accepted receipts
    are included in rollback items so unsent or ambiguous batches are never misreported as applied.
    Never claims automatic restoration.
    """
    contact_updates_to_restore: list[dict[str, Any]] = []
    created_contacts: list[dict[str, Any]] = []
    company_updates_to_restore: list[dict[str, Any]] = []
    created_companies: list[dict[str, Any]] = []
    ambiguous_list = list(ambiguous_batches or [])

    # Map confirmed accepted execution receipts by record id when writes have begun.
    contact_receipts_by_id: dict[str, dict[str, Any]] = {}
    created_contact_receipts: list[dict[str, Any]] = []
    if execution is not None:
        for batch_res in execution.get("contact_batches", []):
            for row_res in batch_res.get("results", []):
                if row_res.get("ok") and row_res.get("status") == "created":
                    created_contact_receipts.append(row_res)
                if row_res.get("ok") and isinstance(row_res.get("id"), str):
                    contact_receipts_by_id[row_res["id"]] = row_res

    company_receipts_by_id: dict[str, dict[str, Any]] = {}
    created_company_receipts: list[dict[str, Any]] = []
    if execution is not None:
        for batch_res in execution.get("company_batches", []):
            for row_res in batch_res.get("results", []):
                if row_res.get("ok") and row_res.get("status") == "created":
                    created_company_receipts.append(row_res)
                if row_res.get("ok") and isinstance(row_res.get("id"), str):
                    company_receipts_by_id[row_res["id"]] = row_res

    for plan in reconciliation["contacts"]["plans"]:
        action = plan["action"]
        before = plan.get("before")
        diff = plan.get("diff") or {}
        if action == "update" and before and diff:
            if execution is not None:
                rec = contact_receipts_by_id.get(before["id"])
                if not rec or rec.get("status") != "updated":
                    continue
            restore_item: dict[str, Any] = {"id": before["id"], "overwrite_fields": True}
            fields_requiring_clear: list[str] = []
            limitations: list[str] = []
            for field in ("name", "company", "notes"):
                if field in diff:
                    prev_val = before.get(field) or ""
                    if prev_val:
                        restore_item[field] = prev_val
                    else:
                        fields_requiring_clear.append(field)
            if "suppressed" in diff and diff["suppressed"].get("before") is False:
                limitations.append(
                    "Suppression added during import cannot be cleared by an agent; a human workspace "
                    "owner must review and clear global suppression if appropriate"
                )
            if fields_requiring_clear:
                limitations.append(
                    "Field(s) "
                    + ", ".join(fields_requiring_clear)
                    + " were previously blank; contact_bulk_upsert ignores blank values so clearing "
                    "them back to empty requires contact_update or console edit"
                )
            contact_updates_to_restore.append({
                "row": plan["row"],
                "contact_id": before["id"],
                "before": before,
                "applied_diff": diff,
                "restore_item": restore_item if len(restore_item) > 2 else None,
                "fields_requiring_clear": fields_requiring_clear,
                "limitations": limitations,
            })
        elif action in ("create", "planned_upsert", "planned_create") and execution is None:
            created_contacts.append({
                "row": plan["row"],
                "id": None,
                "external_id": plan.get("external_id"),
                "email": plan.get("email"),
                "status": "planned_create",
                "containment_note": (
                    "Harksome preserves audit history and has no MCP delete tool. After applying, "
                    "created contacts can be suppressed via revert --suppress-created or removed via "
                    "separate operator-assisted deletion."
                ),
            })

    if execution is not None:
        for rec in created_contact_receipts:
            contact_obj = rec.get("contact") if isinstance(rec.get("contact"), dict) else {}
            cid = rec.get("id")
            created_contacts.append({
                "id": cid,
                "external_id": rec.get("external_id"),
                "email": contact_obj.get("email"),
                "name": contact_obj.get("name"),
                "already_suppressed": bool(contact_obj.get("suppressed", False)),
                "suppress_containment_item": {
                    "id": cid,
                    "suppressed": True,
                },
            })

    for plan in reconciliation["companies"]["plans"]:
        action = plan["action"]
        before = plan.get("before")
        diff = plan.get("diff") or {}
        if action == "update" and before and diff:
            if execution is not None:
                rec = company_receipts_by_id.get(before["id"])
                if not rec or rec.get("status") != "updated":
                    continue
            restore_item, merge_props, notes = _company_restore_item(before, diff)
            company_updates_to_restore.append({
                "row": plan["row"],
                "company_id": before["id"],
                "before": before,
                "applied_diff": diff,
                "restore_item": restore_item,
                "merge_properties": merge_props,
                "merge_contacts": False,
                "limitations": notes,
            })
        elif action in ("create", "planned_upsert", "planned_create") and execution is None:
            created_companies.append({
                "row": plan["row"],
                "id": None,
                "external_id": plan.get("external_id"),
                "title": plan.get("title"),
                "domain": plan.get("domain"),
                "status": "planned_create",
                "containment_note": (
                    "Harksome has no MCP record delete tool. After applying, created companies can "
                    "be unlinked/archived via revert --archive-created-companies or removed via "
                    "separate operator-assisted deletion."
                ),
            })

    if execution is not None:
        for rec in created_company_receipts:
            comp_obj = rec.get("company") if isinstance(rec.get("company"), dict) else {}
            cid = rec.get("id")
            created_companies.append({
                "id": cid,
                "external_id": rec.get("external_id"),
                "title": comp_obj.get("title"),
                "archive_containment_item": {
                    "id": cid,
                    "stage": "archived",
                    "contact_ids": [],
                },
            })

    limitations = [
        "No automatic restoration is performed on failure or interruption; any compensating rollback "
        "requires an explicit manual `revert --apply` after reviewing this report and workspace state.",
        "Harksome's MCP surface is intentionally non-destructive; hard record or workspace deletion "
        "requires a separate operator-assisted deletion request (see docs/customer-data.md).",
        "Global contact suppression cannot be cleared by bulk import or external agents; only a "
        "human workspace owner can reverse global opt-out.",
        "Marketing consent / topic subscriptions are never modified by CSV import or revert.",
    ]
    if ambiguous_list:
        limitations.insert(
            0,
            f"{len(ambiguous_list)} interrupted batch(es) have ambiguous server state and are excluded "
            "from confirmed rollback items; inspect workspace exports (contact_export/company_export) "
            "before retrying idempotently or running revert.",
        )

    return {
        "reversible_over_mcp": True,
        "automatic_restoration": False,
        "contact_updates_to_restore": contact_updates_to_restore,
        "company_updates_to_restore": company_updates_to_restore,
        "created_contacts": created_contacts,
        "created_companies": created_companies,
        "ambiguous_operations": ambiguous_list,
        "limitations": limitations,
    }


# ---------------------------------------------------------------------------
# Export CSV / JSON Serialization (Lossless Roundtrip)
# ---------------------------------------------------------------------------


def serialize_contacts_csv(contacts: list[dict[str, Any]]) -> str:
    buf = io.StringIO(newline="")
    writer = csv.DictWriter(buf, fieldnames=list(CONTACT_EXPORT_COLUMNS), lineterminator="\n")
    writer.writeheader()
    for c in contacts:
        aliases = c.get("aliases") or []
        alias_emails = ";".join(
            str(a.get("email", "")).strip()
            for a in aliases
            if isinstance(a, dict) and str(a.get("email", "")).strip()
        )
        topics = c.get("topics") or []
        addresses = c.get("addresses") if isinstance(c.get("addresses"), dict) else {}
        record_ids = c.get("record_ids") or []
        writer.writerow({
            "id": c.get("id", ""),
            "name": c.get("name", ""),
            "email": c.get("email", ""),
            "company": c.get("company", ""),
            "notes": c.get("notes", ""),
            "suppressed": "true" if c.get("suppressed") else "false",
            "version": c.get("version", ""),
            "updated_at": c.get("updated_at", ""),
            "canonical_contact_id": c.get("canonical_contact_id", c.get("id", "")),
            "is_alias": "true" if c.get("is_alias") else "false",
            "alias_emails": alias_emails,
            "topics": ";".join(str(t) for t in topics),
            "linkedin_url": addresses.get("linkedin", ""),
            "addresses_json": json.dumps(addresses, sort_keys=True, ensure_ascii=False) if addresses else "",
            "record_ids": ";".join(str(r) for r in record_ids),
        })
    return buf.getvalue()


def serialize_companies_csv(companies: list[dict[str, Any]]) -> str:
    buf = io.StringIO(newline="")
    writer = csv.DictWriter(buf, fieldnames=list(COMPANY_EXPORT_COLUMNS), lineterminator="\n")
    writer.writeheader()
    for comp in companies:
        props = _company_properties_dict(comp)
        custom_attrs: dict[str, Any] = {}
        reserved_meta: dict[str, Any] = {}
        for k, v in sorted(props.items()):
            if k in ("domain", "website", "industry", "size", "location"):
                continue
            if k in RESERVED_COMPANY_ATTRIBUTES:
                reserved_meta[k] = v
            else:
                custom_attrs[k] = v
        contact_ids = comp.get("contact_ids") or []
        writer.writerow({
            "id": comp.get("id", ""),
            "title": comp.get("title", ""),
            "domain": props.get("domain", ""),
            "website": props.get("website", ""),
            "industry": props.get("industry", ""),
            "size": props.get("size", ""),
            "location": props.get("location", ""),
            "stage": comp.get("stage", ""),
            "notes": comp.get("notes", ""),
            "parent_id": comp.get("parent_id") or "",
            "attributes_json": json.dumps(custom_attrs, sort_keys=True, ensure_ascii=False) if custom_attrs else "",
            "contact_ids": ";".join(str(cid) for cid in contact_ids),
            "version": comp.get("version", ""),
            "created_at": comp.get("created_at", ""),
            "updated_at": comp.get("updated_at", ""),
            "child_count": comp.get("child_count", 0),
            "source_metadata_json": (
                json.dumps(reserved_meta, sort_keys=True, ensure_ascii=False) if reserved_meta else ""
            ),
        })
    return buf.getvalue()


# ---------------------------------------------------------------------------
# High-Level Operations (Preflight / Import / Export / Revert / Check)
# ---------------------------------------------------------------------------


DEFAULT_RECOVERY_DIR = Path(".local/harksome-recovery")


def _default_recovery_checkpoint_path(
    workspace_id: str | None,
    *,
    environ: dict[str, str] | None = None,
) -> Path:
    env = os.environ if environ is None else environ
    raw_dir = (env.get("HARKSOME_RECOVERY_DIR") or "").strip()
    base_dir = Path(raw_dir) if raw_dir else DEFAULT_RECOVERY_DIR
    ws_tag = (workspace_id or "workspace")[:8]
    ts = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    return base_dir / f"import-{ws_tag}-{ts}-{uuid4().hex[:8]}.checkpoint.json"


def _sanitize_value(val: Any, secrets: list[str]) -> Any:
    if isinstance(val, str):
        return redact_secrets(val, secrets)
    if isinstance(val, list):
        return [_sanitize_value(x, secrets) for x in val]
    if isinstance(val, dict):
        return {str(k): _sanitize_value(v, secrets) for k, v in val.items()}
    return val


def _sanitize_batch_receipt(
    resp: dict[str, Any],
    *,
    entity: str,
    batch_index: int,
    tool: str,
    request_id: str,
    request_bytes: int,
    secrets: list[str],
) -> dict[str, Any]:
    raw_summary = resp.get("summary") if isinstance(resp.get("summary"), dict) else {}
    summary = {
        k: int(raw_summary.get(k, 0))
        for k in ("total", "created", "updated", "unchanged", "replayed", "failed")
    }
    sanitized_results: list[dict[str, Any]] = []
    for row in resp.get("results") or []:
        if not isinstance(row, dict):
            continue
        entry: dict[str, Any] = {
            "index": row.get("index"),
            "external_id": _sanitize_value(row.get("external_id"), secrets),
            "ok": bool(row.get("ok")),
            "status": _sanitize_value(row.get("status"), secrets),
            "replayed": bool(row.get("replayed", False)),
        }
        if isinstance(row.get("id"), str):
            entry["id"] = row["id"]
        if isinstance(row.get("version"), int):
            entry["version"] = row["version"]
        if isinstance(row.get("error"), str):
            entry["error"] = redact_secrets(row["error"], secrets)
        if entity == "contacts":
            if isinstance(row.get("aliased_from"), str):
                entry["aliased_from"] = row["aliased_from"]
            if row.get("alias_conflict") is True:
                entry["alias_conflict"] = True
            if isinstance(row.get("skipped_fields"), list):
                entry["skipped_fields"] = [str(f) for f in row["skipped_fields"]]
            if isinstance(row.get("skipped_reason"), str):
                entry["skipped_reason"] = redact_secrets(row["skipped_reason"], secrets)
            c_obj = row.get("contact")
            if isinstance(c_obj, dict):
                entry["contact"] = {
                    "id": c_obj.get("id"),
                    "email": _sanitize_value(c_obj.get("email"), secrets),
                    "name": _sanitize_value(c_obj.get("name"), secrets),
                    "suppressed": bool(c_obj.get("suppressed", False)),
                    "version": c_obj.get("version"),
                }
        else:
            co_obj = row.get("company")
            if isinstance(co_obj, dict):
                entry["company"] = {
                    "id": co_obj.get("id"),
                    "title": _sanitize_value(co_obj.get("title"), secrets),
                    "stage": _sanitize_value(co_obj.get("stage"), secrets),
                    "version": co_obj.get("version"),
                }
        sanitized_results.append(entry)

    return {
        "batch_index": batch_index,
        "tool": tool,
        "request_id": request_id,
        "request_bytes": request_bytes,
        "status": "accepted",
        "accepted_at": _utc_now_iso(),
        "summary": summary,
        "results": sanitized_results,
    }


def _summarize_batch_item_identities(
    entity: str,
    items: list[dict[str, Any]],
    secrets: list[str],
) -> list[dict[str, Any]]:
    identities: list[dict[str, Any]] = []
    for idx, item in enumerate(items):
        if entity == "contacts":
            identities.append({
                "index": idx,
                "id": item.get("id"),
                "external_id": _sanitize_value(item.get("external_id"), secrets),
                "email": _sanitize_value(item.get("email"), secrets),
            })
        else:
            identities.append({
                "index": idx,
                "id": item.get("id"),
                "external_id": _sanitize_value(item.get("external_id"), secrets),
                "title": _sanitize_value(item.get("title"), secrets),
                "domain": _sanitize_value(item.get("domain"), secrets),
            })
    return identities


def _classify_batch_failure(exc: BaseException) -> str:
    """Return 'rejected' only for pre-commit refusals; otherwise 'ambiguous'."""
    if isinstance(exc, (AuthError, PolicyError)):
        return "rejected"
    return "ambiguous"


def _persist_checkpoint(
    checkpoint_path: Path | str | None,
    report: dict[str, Any],
    *,
    secrets: list[str],
    exclusive: bool = False,
) -> Path | None:
    if checkpoint_path is None:
        return None
    target = Path(checkpoint_path)
    if target.parent and not target.parent.exists():
        target.parent.mkdir(parents=True, exist_ok=True)
        with contextlib.suppress(OSError):
            os.chmod(target.parent, 0o700)
    payload = json.dumps(report, indent=2, sort_keys=True, ensure_ascii=False) + "\n"
    return _atomic_write_text(target, payload, secrets=secrets, exclusive=exclusive)


def build_import_report(
    *,
    contacts_path: Path | str | None = None,
    companies_path: Path | str | None = None,
    mapping_path: Path | str | None = None,
    contact_overrides: dict[str, str] | None = None,
    company_overrides: dict[str, str] | None = None,
    source: str = DEFAULT_SOURCE,
    mode: str = "upsert",
    overwrite_fields: bool = False,
    allow_alias_updates: bool = False,
    merge_properties: bool = True,
    merge_contacts: bool = True,
    append_extra_to_notes: bool = False,
    company_extra_to_attributes: bool = False,
    link_contacts: bool = True,
    batch_size: int = DEFAULT_BATCH_SIZE,
    request_prefix: str | None = None,
    apply: bool = False,
    reconcile_live: bool = False,
    destination: str | None = None,
    workspace_id: str | None = None,
    expect_agent: str | None = None,
    expect_workspace_name: str | None = None,
    allow_restricted_live: bool = False,
    skip_invalid: bool = False,
    token_env: str = DEFAULT_TOKEN_ENV,
    page_size: int = DEFAULT_EXPORT_PAGE_SIZE,
    max_pages: int = DEFAULT_MAX_EXPORT_PAGES,
    rpc_retries: int = DEFAULT_RPC_RETRIES,
    rpc_timeout: int = DEFAULT_RPC_TIMEOUT,
    client_factory=None,
    environ: dict[str, str] | None = None,
    checkpoint_path: Path | str | None = None,
    secrets: list[str] | None = None,
) -> dict[str, Any]:
    """Run offline preview, live dry-run reconciliation, or explicit bounded MCP import.

    When `apply=True` and `checkpoint_path` is supplied, atomically checkpoints preflight
    and pre-write snapshots before the first write, updates the checkpoint before and after
    every bounded MCP batch with sanitized accepted receipts, and flags ambiguous operations
    on mid-run failure or interruption without ever claiming automatic restoration.
    """
    if not contacts_path and not companies_path:
        raise ValidationError("Provide at least one of --contacts or --companies")
    if mode not in _VALID_MODES:
        raise ValidationError(f"Unsupported mode {mode!r}")

    if apply:
        if not destination:
            raise PolicyError("--apply requires an explicit --destination")
        if not workspace_id:
            raise PolicyError("--apply requires an explicit --workspace-id <UUID>")

    if reconcile_live and not apply:
        if not destination or not workspace_id:
            raise PolicyError("--reconcile-live requires both --destination and --workspace-id <UUID>")

    active_secrets = list(secrets or [])
    for s in collect_active_secrets(token_env, environ=environ):
        if s not in active_secrets:
            active_secrets.append(s)

    file_contact_map, file_company_map = load_mapping_file(mapping_path)
    merged_contact_map = {**file_contact_map, **(contact_overrides or {})}
    merged_company_map = {**file_company_map, **(company_overrides or {})}

    contacts_pf = (
        preflight_contacts_csv(
            contacts_path,
            source=source,
            overrides=merged_contact_map,
            append_extra_to_notes=append_extra_to_notes,
        )
        if contacts_path
        else None
    )
    companies_pf = (
        preflight_companies_csv(
            companies_path,
            overrides=merged_company_map,
            extra_to_attributes=company_extra_to_attributes,
        )
        if companies_path
        else None
    )

    workspace_verification: dict[str, Any] | None = None
    live_contacts: list[dict[str, Any]] | None = None
    live_companies: list[dict[str, Any]] | None = None
    client: McpClient | None = None
    resolved_ws_id = parse_uuid(workspace_id, "workspace_id") if workspace_id else None

    if apply or reconcile_live:
        assert destination is not None and resolved_ws_id is not None
        required_tools: list[str] = []
        if contacts_pf is not None:
            required_tools.append("contact_export")
            if apply:
                required_tools.append("contact_bulk_upsert")
        if companies_pf is not None:
            required_tools.append("company_export")
            if apply:
                required_tools.append("company_bulk_upsert")

        if client_factory is not None:
            client = client_factory(destination)
        else:
            token = load_agent_token(token_env, environ=environ)
            if token not in active_secrets:
                active_secrets.append(token)
            client = McpClient(
                destination,
                token=token,
                timeout=rpc_timeout,
                retries=rpc_retries,
            )

        workspace_verification = client.verify_workspace_and_tools(
            workspace_id=resolved_ws_id,
            required_tools=required_tools,
            require_write=apply,
            expect_agent=expect_agent,
            expect_workspace_name=expect_workspace_name,
            allow_restricted_live=allow_restricted_live,
        )

        if contacts_pf is not None:
            exported_c = client.export_contacts(
                workspace_id=resolved_ws_id,
                page_size=page_size,
                include_aliases=True,
                include_details=True,
                max_pages=max_pages,
            )
            live_contacts = exported_c["contacts"]
        if companies_pf is not None:
            exported_co = client.export_companies(
                workspace_id=resolved_ws_id,
                page_size=page_size,
                max_pages=max_pages,
            )
            live_companies = exported_co["companies"]

    reconciliation = reconcile_import_plan(
        contacts_preflight=contacts_pf,
        companies_preflight=companies_pf,
        live_contacts=live_contacts,
        live_companies=live_companies,
        mode=mode,
        overwrite_fields=overwrite_fields,
        allow_alias_updates=allow_alias_updates,
        merge_properties=merge_properties,
        merge_contacts=merge_contacts,
        link_contacts=link_contacts,
    )

    blocking_contact_errors = [
        p for p in reconciliation["contacts"]["plans"] if p["errors"]
    ]
    blocking_company_errors = [
        p for p in reconciliation["companies"]["plans"] if p["errors"]
    ]

    # Build executable contact and company items (excluding rows with errors or unchanged live rows).
    executable_contact_plans = [
        p
        for p in reconciliation["contacts"]["plans"]
        if not p["errors"] and p["action"] not in ("unchanged", "alias_conflict")
    ]
    executable_company_plans = [
        p
        for p in reconciliation["companies"]["plans"]
        if not p["errors"] and p["action"] != "unchanged"
    ]

    contact_base_args: dict[str, Any] = {
        "mode": mode,
        "source": source.strip(),
        "overwrite_fields": overwrite_fields,
        "allow_alias_updates": allow_alias_updates,
    }
    company_base_args: dict[str, Any] = {
        "mode": mode,
        "merge_properties": merge_properties,
        "merge_contacts": merge_contacts,
    }

    contact_batches = chunk_bulk_operations(
        "contact_bulk_upsert",
        [p["item"] for p in executable_contact_plans],
        base_args=contact_base_args,
        workspace_id=resolved_ws_id,
        batch_size=batch_size,
        request_prefix=request_prefix,
    )
    company_batches = chunk_bulk_operations(
        "company_bulk_upsert",
        [p["item"] for p in executable_company_plans],
        base_args=company_base_args,
        workspace_id=resolved_ws_id,
        batch_size=batch_size,
        request_prefix=request_prefix,
    )

    preflight_section = {
        "contacts": _strip_raw_rows_for_preflight_summary(contacts_pf) if contacts_pf else None,
        "companies": _strip_raw_rows_for_preflight_summary(companies_pf) if companies_pf else None,
        "blocking_error_count": len(blocking_contact_errors) + len(blocking_company_errors),
    }
    options_section = {
        "upsert_mode": mode,
        "source": source.strip(),
        "overwrite_fields": overwrite_fields,
        "allow_alias_updates": allow_alias_updates,
        "merge_properties": merge_properties,
        "merge_contacts": merge_contacts,
        "link_contacts": link_contacts,
        "batch_size": batch_size,
        "skip_invalid": skip_invalid,
    }
    checkpoint_str = str(checkpoint_path) if checkpoint_path is not None else None

    def _batch_summaries(batches_list: list[dict[str, Any]], statuses: list[str]) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for idx, b in enumerate(batches_list):
            out.append({
                "batch_index": b["batch_index"],
                "tool": b["tool"],
                "request_id": b["request_id"],
                "item_count": b["item_count"],
                "request_bytes": b["request_bytes"],
                "status": statuses[idx] if idx < len(statuses) else "planned",
            })
        return out

    def _assemble_report(
        *,
        current_mode: str,
        current_execution: dict[str, Any] | None,
        contact_statuses: list[str],
        company_statuses: list[str],
        ambiguous_batches: list[dict[str, Any]],
        recovery_status: str,
        interrupted: bool = False,
        failure_error: str | None = None,
    ) -> dict[str, Any]:
        reversal_plan = build_reversal_plan(
            reconciliation,
            execution=current_execution,
            ambiguous_batches=ambiguous_batches,
        )
        accepted_contacts = len(current_execution["contact_batches"]) if current_execution else 0
        accepted_companies = len(current_execution["company_batches"]) if current_execution else 0
        writes_performed = bool(accepted_contacts or accepted_companies)
        recovery_section: dict[str, Any] = {
            "checkpoint_path": checkpoint_str,
            "status": recovery_status,
            "interrupted": interrupted,
            "partial_writes_committed": writes_performed and recovery_status != "completed",
            "has_ambiguous_operations": bool(ambiguous_batches),
            "automatic_restoration": False,
            "automatic_restoration_note": (
                "No automatic rollback or restoration is performed. Inspect accepted receipts and "
                "reconcile any ambiguous operations against live workspace exports before retrying "
                "idempotently or running `revert --apply`."
            ),
            "accepted_batches": {
                "contacts": accepted_contacts,
                "companies": accepted_companies,
            },
            "ambiguous_batches": list(ambiguous_batches),
        }
        if failure_error is not None:
            recovery_section["error"] = redact_secrets(failure_error, active_secrets)
            recovery_section["failed_at"] = _utc_now_iso()

        return {
            "schema_version": SCHEMA_VERSION,
            "generated_at": _utc_now_iso(),
            "mode": current_mode,
            "writes_performed": writes_performed,
            "marketing_consent_policy": (
                "Marketing consent is never marked by default; opt-in columns are ignored and explicit "
                "opt-out signals enforce protective suppression=true."
            ),
            "options": options_section,
            "workspace": workspace_verification,
            "preflight": preflight_section,
            "reconciliation": reconciliation,
            "batches": {
                "contacts": _batch_summaries(contact_batches, contact_statuses),
                "companies": _batch_summaries(company_batches, company_statuses),
            },
            "execution": current_execution,
            "recovery": recovery_section,
            "reversal": reversal_plan,
        }

    if not apply:
        report_mode = "live_dry_run" if reconcile_live else "offline_preview"
        return _assemble_report(
            current_mode=report_mode,
            current_execution=None,
            contact_statuses=["planned"] * len(contact_batches),
            company_statuses=["planned"] * len(company_batches),
            ambiguous_batches=[],
            recovery_status="dry_run",
        )

    if (blocking_contact_errors or blocking_company_errors) and not skip_invalid:
        total_blocking = len(blocking_contact_errors) + len(blocking_company_errors)
        raise ValidationError(
            f"Refusing --apply: {total_blocking} row(s) have preflight or reconciliation errors. "
            "Fix the CSV rows or pass --skip-invalid to apply valid rows only."
        )

    assert client is not None and resolved_ws_id is not None
    contact_batch_results: list[dict[str, Any]] = []
    company_batch_results: list[dict[str, Any]] = []
    ambiguous_batches: list[dict[str, Any]] = []
    contact_statuses = ["pending"] * len(contact_batches)
    company_statuses = ["pending"] * len(company_batches)
    started_at = _utc_now_iso()

    def _current_execution() -> dict[str, Any]:
        return {
            "started_at": started_at,
            "updated_at": _utc_now_iso(),
            "contacts_summary": _aggregate_batch_summaries(contact_batch_results),
            "companies_summary": _aggregate_batch_summaries(company_batch_results),
            "contact_batches": list(contact_batch_results),
            "company_batches": list(company_batch_results),
        }

    # Durable pre-write atomic checkpoint: persists preflight, workspace identity, before-snapshots,
    # and planned deterministic batch request_ids BEFORE the very first write leaves this process.
    prewrite_report = _assemble_report(
        current_mode="apply_in_progress",
        current_execution=_current_execution(),
        contact_statuses=contact_statuses,
        company_statuses=company_statuses,
        ambiguous_batches=ambiguous_batches,
        recovery_status="preflight_checkpointed",
    )
    _persist_checkpoint(checkpoint_path, prewrite_report, secrets=active_secrets, exclusive=True)

    # Track resolved contact IDs by CSV row number for company linking.
    resolved_contact_id_by_row: dict[int, str] = {}
    for p in reconciliation["contacts"]["plans"]:
        if p.get("matched_id"):
            resolved_contact_id_by_row[p["row"]] = p["matched_id"]

    active_entity: str | None = None
    active_batch_idx: int | None = None
    active_batch: dict[str, Any] | None = None

    try:
        plan_cursor = 0
        for idx_b, batch in enumerate(contact_batches):
            batch_plans = executable_contact_plans[plan_cursor : plan_cursor + batch["item_count"]]
            plan_cursor += batch["item_count"]

            active_entity = "contacts"
            active_batch_idx = idx_b
            active_batch = batch
            contact_statuses[idx_b] = "in_flight"
            _persist_checkpoint(
                checkpoint_path,
                _assemble_report(
                    current_mode="apply_in_progress",
                    current_execution=_current_execution(),
                    contact_statuses=contact_statuses,
                    company_statuses=company_statuses,
                    ambiguous_batches=ambiguous_batches,
                    recovery_status="in_progress",
                ),
                secrets=active_secrets,
            )

            call_args = dict(batch["arguments"])
            call_args.pop("workspace_id", None)
            resp = client.call_tool(
                "contact_bulk_upsert",
                call_args,
                workspace_id=resolved_ws_id,
                retry_transient=True,
            )
            receipt = _sanitize_batch_receipt(
                resp,
                entity="contacts",
                batch_index=batch["batch_index"],
                tool="contact_bulk_upsert",
                request_id=batch["request_id"],
                request_bytes=batch["request_bytes"],
                secrets=active_secrets,
            )
            contact_batch_results.append(receipt)
            contact_statuses[idx_b] = "accepted"
            active_entity = None
            active_batch_idx = None
            active_batch = None

            for idx, row_res in enumerate(receipt.get("results", [])):
                if row_res.get("ok") and isinstance(row_res.get("id"), str) and idx < len(batch_plans):
                    resolved_contact_id_by_row[batch_plans[idx]["row"]] = row_res["id"]

            _persist_checkpoint(
                checkpoint_path,
                _assemble_report(
                    current_mode="apply_in_progress",
                    current_execution=_current_execution(),
                    contact_statuses=contact_statuses,
                    company_statuses=company_statuses,
                    ambiguous_batches=ambiguous_batches,
                    recovery_status="in_progress",
                ),
                secrets=active_secrets,
            )

        # Inject newly created / resolved contact UUIDs into matched companies before company_bulk_upsert.
        if link_contacts and companies_pf is not None and resolved_contact_id_by_row:
            updated_company_items = False
            for p in reconciliation["companies"]["plans"]:
                if p["errors"] or not p.get("matched_contact_rows"):
                    continue
                extra_ids = [
                    resolved_contact_id_by_row[c_row]
                    for c_row in p["matched_contact_rows"]
                    if c_row in resolved_contact_id_by_row
                ]
                if not extra_ids:
                    continue
                existing_ids = list(p["item"].get("contact_ids") or [])
                combined = sorted(set(existing_ids) | set(extra_ids))[:MAX_COMPANY_CONTACTS]
                if combined != sorted(set(existing_ids)):
                    p["item"]["contact_ids"] = combined
                    if p["before"] is not None:
                        p["diff"] = _compute_company_diff(
                            p["before"],
                            p["item"],
                            merge_properties=merge_properties,
                            merge_contacts=merge_contacts,
                        )
                        p["action"] = "update" if p["diff"] else "unchanged"
                    updated_company_items = True

            if updated_company_items:
                executable_company_plans = [
                    p
                    for p in reconciliation["companies"]["plans"]
                    if not p["errors"] and p["action"] != "unchanged"
                ]
                company_batches = chunk_bulk_operations(
                    "company_bulk_upsert",
                    [p["item"] for p in executable_company_plans],
                    base_args=company_base_args,
                    workspace_id=resolved_ws_id,
                    batch_size=batch_size,
                    request_prefix=request_prefix,
                )
                company_statuses = ["pending"] * len(company_batches)
                _persist_checkpoint(
                    checkpoint_path,
                    _assemble_report(
                        current_mode="apply_in_progress",
                        current_execution=_current_execution(),
                        contact_statuses=contact_statuses,
                        company_statuses=company_statuses,
                        ambiguous_batches=ambiguous_batches,
                        recovery_status="in_progress",
                    ),
                    secrets=active_secrets,
                )

        for idx_b, batch in enumerate(company_batches):
            active_entity = "companies"
            active_batch_idx = idx_b
            active_batch = batch
            company_statuses[idx_b] = "in_flight"
            _persist_checkpoint(
                checkpoint_path,
                _assemble_report(
                    current_mode="apply_in_progress",
                    current_execution=_current_execution(),
                    contact_statuses=contact_statuses,
                    company_statuses=company_statuses,
                    ambiguous_batches=ambiguous_batches,
                    recovery_status="in_progress",
                ),
                secrets=active_secrets,
            )

            call_args = dict(batch["arguments"])
            call_args.pop("workspace_id", None)
            resp = client.call_tool(
                "company_bulk_upsert",
                call_args,
                workspace_id=resolved_ws_id,
                retry_transient=True,
            )
            receipt = _sanitize_batch_receipt(
                resp,
                entity="companies",
                batch_index=batch["batch_index"],
                tool="company_bulk_upsert",
                request_id=batch["request_id"],
                request_bytes=batch["request_bytes"],
                secrets=active_secrets,
            )
            company_batch_results.append(receipt)
            company_statuses[idx_b] = "accepted"
            active_entity = None
            active_batch_idx = None
            active_batch = None

            _persist_checkpoint(
                checkpoint_path,
                _assemble_report(
                    current_mode="apply_in_progress",
                    current_execution=_current_execution(),
                    contact_statuses=contact_statuses,
                    company_statuses=company_statuses,
                    ambiguous_batches=ambiguous_batches,
                    recovery_status="in_progress",
                ),
                secrets=active_secrets,
            )
    except (Exception, KeyboardInterrupt) as exc:
        is_interrupt = isinstance(exc, KeyboardInterrupt)
        raw_err = "Interrupted by user (KeyboardInterrupt)" if is_interrupt else str(exc)
        safe_err = redact_secrets(raw_err, active_secrets)

        if active_entity is not None and active_batch_idx is not None and active_batch is not None:
            outcome = "ambiguous" if is_interrupt else _classify_batch_failure(exc)
            statuses = contact_statuses if active_entity == "contacts" else company_statuses
            statuses[active_batch_idx] = outcome
            if outcome == "ambiguous":
                ambiguous_batches.append({
                    "entity": active_entity,
                    "batch_index": active_batch["batch_index"],
                    "tool": active_batch["tool"],
                    "request_id": active_batch["request_id"],
                    "item_count": active_batch["item_count"],
                    "item_identities": _summarize_batch_item_identities(
                        active_entity,
                        list(active_batch["arguments"].get("items") or []),
                        active_secrets,
                    ),
                    "reason": safe_err,
                    "interrupted_at": _utc_now_iso(),
                    "resolution": (
                        "Server outcome is uncertain; this batch may have partially or fully committed. "
                        "Inspect live workspace state (contact_export/company_export) before retrying "
                        "or running revert. Preserve this checkpoint and use a new report path."
                    ),
                })

        for i, st in enumerate(contact_statuses):
            if st == "pending":
                contact_statuses[i] = "not_sent"
        for i, st in enumerate(company_statuses):
            if st == "pending":
                company_statuses[i] = "not_sent"

        fail_mode = "interrupted" if is_interrupt else "partial_failure"
        if ambiguous_batches:
            rec_status = (
                "interrupted_with_ambiguous_operations"
                if is_interrupt
                else "partial_failure_with_ambiguous_operations"
            )
        else:
            rec_status = "interrupted" if is_interrupt else "partial_failure"

        failed_report = _assemble_report(
            current_mode=fail_mode,
            current_execution=_current_execution(),
            contact_statuses=contact_statuses,
            company_statuses=company_statuses,
            ambiguous_batches=ambiguous_batches,
            recovery_status=rec_status,
            interrupted=True,
            failure_error=safe_err,
        )
        saved_checkpoint = _persist_checkpoint(checkpoint_path, failed_report, secrets=active_secrets)

        accepted_total = len(contact_batch_results) + len(company_batch_results)
        cp_note = f" Durable recovery checkpoint saved to {saved_checkpoint}." if saved_checkpoint else ""
        amb_note = (
            f" {len(ambiguous_batches)} in-flight batch(es) flagged ambiguous."
            if ambiguous_batches
            else ""
        )
        raise PartialApplyError(
            f"Import failed partway after {accepted_total} accepted batch(es): {safe_err}."
            f"{amb_note}{cp_note} No automatic restoration was performed.",
            checkpoint_path=saved_checkpoint,
            report=failed_report,
            interrupted=is_interrupt,
            cause=exc,
        ) from exc

    final_execution = _current_execution()
    final_execution["applied_at"] = _utc_now_iso()
    final_report = _assemble_report(
        current_mode="applied",
        current_execution=final_execution,
        contact_statuses=contact_statuses,
        company_statuses=company_statuses,
        ambiguous_batches=ambiguous_batches,
        recovery_status="completed",
        interrupted=False,
    )
    _persist_checkpoint(checkpoint_path, final_report, secrets=active_secrets)
    return final_report


def _strip_raw_rows_for_preflight_summary(pf: dict[str, Any]) -> dict[str, Any]:
    return {
        "file": pf["file"],
        "mapping": pf["mapping"],
        "summary": pf["summary"],
        "deduplication": pf["deduplication"],
        "errors": pf["errors"],
        "warnings": pf["warnings"],
    }


def _aggregate_batch_summaries(batch_results: list[dict[str, Any]]) -> dict[str, int]:
    totals = {"batches": len(batch_results), "total": 0, "created": 0, "updated": 0, "unchanged": 0, "replayed": 0, "failed": 0}
    for br in batch_results:
        s = br.get("summary") or {}
        for k in ("total", "created", "updated", "unchanged", "replayed", "failed"):
            totals[k] += int(s.get(k, 0))
    return totals


def run_export(
    *,
    destination: str,
    workspace_id: str,
    entity: str = "both",
    contacts_out: Path | str | None = None,
    companies_out: Path | str | None = None,
    json_out: Path | str | None = None,
    page_size: int = DEFAULT_EXPORT_PAGE_SIZE,
    max_pages: int = DEFAULT_MAX_EXPORT_PAGES,
    query: str | None = None,
    suppressed: bool | None = None,
    stage: str | None = None,
    updated_since: str | None = None,
    include_aliases: bool = False,
    include_details: bool = True,
    expect_agent: str | None = None,
    expect_workspace_name: str | None = None,
    token_env: str = DEFAULT_TOKEN_ENV,
    rpc_retries: int = DEFAULT_RPC_RETRIES,
    rpc_timeout: int = DEFAULT_RPC_TIMEOUT,
    client_factory=None,
    environ: dict[str, str] | None = None,
    secrets: list[str] | None = None,
) -> dict[str, Any]:
    """Export workspace contacts and/or companies via paginated MCP tools."""
    if entity not in ("contacts", "companies", "both"):
        raise ValidationError("entity must be contacts, companies, or both")
    target_ws = parse_uuid(workspace_id, "workspace_id")
    required_tools: list[str] = []
    if entity in ("contacts", "both"):
        required_tools.append("contact_export")
    if entity in ("companies", "both"):
        required_tools.append("company_export")

    active_secrets = list(secrets or [])
    if client_factory is not None:
        client = client_factory(destination)
    else:
        token = load_agent_token(token_env, environ=environ)
        active_secrets = collect_active_secrets(token_env, loaded_token=token, environ=environ)
        client = McpClient(destination, token=token, timeout=rpc_timeout, retries=rpc_retries)

    verification = client.verify_workspace_and_tools(
        workspace_id=target_ws,
        required_tools=required_tools,
        require_write=False,
        expect_agent=expect_agent,
        expect_workspace_name=expect_workspace_name,
    )

    contacts_data: dict[str, Any] | None = None
    companies_data: dict[str, Any] | None = None
    files_written: dict[str, str] = {}

    if entity in ("contacts", "both"):
        contacts_data = client.export_contacts(
            workspace_id=target_ws,
            page_size=page_size,
            query=query,
            suppressed=suppressed,
            updated_since=updated_since,
            include_aliases=include_aliases,
            include_details=include_details,
            max_pages=max_pages,
        )
        if contacts_out:
            csv_text = serialize_contacts_csv(contacts_data["contacts"])
            written = _atomic_write_text(contacts_out, csv_text, secrets=active_secrets)
            files_written["contacts_csv"] = str(written)

    if entity in ("companies", "both"):
        companies_data = client.export_companies(
            workspace_id=target_ws,
            page_size=page_size,
            query=query,
            stage=stage,
            updated_since=updated_since,
            max_pages=max_pages,
        )
        if companies_out:
            csv_text = serialize_companies_csv(companies_data["companies"])
            written = _atomic_write_text(companies_out, csv_text, secrets=active_secrets)
            files_written["companies_csv"] = str(written)

    archive = {
        "schema_version": SCHEMA_VERSION,
        "exported_at": _utc_now_iso(),
        "workspace": verification,
        "filters": {
            "entity": entity,
            "query": query,
            "suppressed": suppressed,
            "stage": stage,
            "updated_since": updated_since,
            "include_aliases": include_aliases,
            "include_details": include_details,
        },
        "counts": {
            "contacts": contacts_data["count"] if contacts_data else 0,
            "contact_pages": contacts_data["pages"] if contacts_data else 0,
            "companies": companies_data["count"] if companies_data else 0,
            "company_pages": companies_data["pages"] if companies_data else 0,
        },
        "files_written": files_written,
        "contacts": contacts_data["contacts"] if contacts_data else None,
        "companies": companies_data["companies"] if companies_data else None,
    }

    if json_out:
        written = _atomic_write_text(
            json_out,
            json.dumps(archive, indent=2, sort_keys=True, ensure_ascii=False) + "\n",
            secrets=active_secrets,
        )
        files_written["json_archive"] = str(written)
        archive["files_written"] = files_written

    return archive


def _collect_ambiguous_operations_from_report(saved: dict[str, Any]) -> list[dict[str, Any]]:
    """Collect ambiguous or uncleanly crashed (in_flight) batches from a saved checkpoint/report."""
    ambiguous: list[dict[str, Any]] = []
    seen: set[tuple[str, Any, Any]] = set()

    def _add(entry: dict[str, Any]) -> None:
        key = (
            str(entry.get("entity") or ""),
            entry.get("batch_index"),
            entry.get("request_id"),
        )
        if key not in seen:
            seen.add(key)
            ambiguous.append(entry)

    recovery = saved.get("recovery")
    if isinstance(recovery, dict):
        for entry in recovery.get("ambiguous_batches") or []:
            if isinstance(entry, dict):
                _add(entry)
    reversal = saved.get("reversal")
    if isinstance(reversal, dict):
        for entry in reversal.get("ambiguous_operations") or []:
            if isinstance(entry, dict):
                _add(entry)

    batches = saved.get("batches")
    if isinstance(batches, dict):
        for entity in ("contacts", "companies"):
            for entry in batches.get(entity) or []:
                if isinstance(entry, dict) and entry.get("status") in ("in_flight", "ambiguous"):
                    _add({
                        "entity": entity,
                        "batch_index": entry.get("batch_index"),
                        "tool": entry.get("tool"),
                        "request_id": entry.get("request_id"),
                        "item_count": entry.get("item_count"),
                        "reason": (
                            f"Batch recorded as {entry.get('status')!r} in checkpoint; server outcome is uncertain"
                        ),
                    })
    return ambiguous


def run_revert(
    *,
    report_path: Path | str,
    apply: bool = False,
    destination: str | None = None,
    workspace_id: str | None = None,
    expect_agent: str | None = None,
    expect_workspace_name: str | None = None,
    allow_restricted_live: bool = False,
    allow_ambiguous_partial: bool = False,
    suppress_created: bool = False,
    archive_created_companies: bool = False,
    batch_size: int = DEFAULT_BATCH_SIZE,
    request_prefix: str | None = None,
    token_env: str = DEFAULT_TOKEN_ENV,
    rpc_retries: int = DEFAULT_RPC_RETRIES,
    rpc_timeout: int = DEFAULT_RPC_TIMEOUT,
    client_factory=None,
    environ: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Preview (offline by default) or apply safe compensating MCP rollback actions from a saved report."""
    path = Path(report_path)
    if not path.is_file():
        raise ValidationError(f"Report file not found: {path}")
    try:
        saved = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise ValidationError(f"Invalid report JSON {path}: {exc}") from exc
    if not isinstance(saved, dict) or not isinstance(saved.get("reversal"), dict):
        raise ValidationError(f"Report file {path} does not contain a valid reversal plan")

    reversal = saved["reversal"]
    ambiguous_operations = _collect_ambiguous_operations_from_report(saved)
    report_ws = (saved.get("workspace") or {}).get("workspace_id") if isinstance(saved.get("workspace"), dict) else None
    resolved_ws_id = parse_uuid(workspace_id, "workspace_id") if workspace_id else None

    if apply:
        if not destination:
            raise PolicyError("revert --apply requires an explicit --destination")
        if not resolved_ws_id:
            raise PolicyError("revert --apply requires an explicit --workspace-id <UUID>")
        if report_ws and parse_uuid(report_ws, "report workspace_id") != resolved_ws_id:
            raise PolicyError(
                f"Refusing cross-workspace revert: report belongs to workspace {report_ws}, "
                f"but --workspace-id is {resolved_ws_id}"
            )
        if ambiguous_operations and not allow_ambiguous_partial:
            raise PolicyError(
                f"Refusing revert --apply on a partial/interrupted report with {len(ambiguous_operations)} "
                "ambiguous batch(es) whose server outcome is uncertain. Inspect live workspace state "
                "(contact_export/company_export) to reconcile ambiguous batches first, or pass "
                "--allow-ambiguous-partial to revert confirmed accepted batches only."
            )

    contact_items: list[dict[str, Any]] = []
    for entry in reversal.get("contact_updates_to_restore", []):
        if isinstance(entry, dict) and isinstance(entry.get("restore_item"), dict):
            contact_items.append(dict(entry["restore_item"]))
    if suppress_created:
        for entry in reversal.get("created_contacts", []):
            if isinstance(entry, dict) and isinstance(entry.get("suppress_containment_item"), dict):
                if not entry.get("already_suppressed"):
                    contact_items.append(dict(entry["suppress_containment_item"]))

    # Group company restores by merge_properties so reserved properties are preserved.
    company_restore_merge_true: list[dict[str, Any]] = []
    company_restore_merge_false: list[dict[str, Any]] = []
    for entry in reversal.get("company_updates_to_restore", []):
        if isinstance(entry, dict) and isinstance(entry.get("restore_item"), dict):
            if entry.get("merge_properties"):
                company_restore_merge_true.append(dict(entry["restore_item"]))
            else:
                company_restore_merge_false.append(dict(entry["restore_item"]))
    if archive_created_companies:
        for entry in reversal.get("created_companies", []):
            if isinstance(entry, dict) and isinstance(entry.get("archive_containment_item"), dict):
                company_restore_merge_true.append(dict(entry["archive_containment_item"]))

    prefix = request_prefix or "harksome-revert"
    contact_batches = chunk_bulk_operations(
        "contact_bulk_upsert",
        contact_items,
        base_args={"mode": "update_only", "overwrite_fields": True, "allow_alias_updates": False},
        workspace_id=resolved_ws_id,
        batch_size=batch_size,
        request_prefix=prefix,
    )
    company_batches_replace = chunk_bulk_operations(
        "company_bulk_upsert",
        company_restore_merge_false,
        base_args={"mode": "update_only", "merge_properties": False, "merge_contacts": False},
        workspace_id=resolved_ws_id,
        batch_size=batch_size,
        request_prefix=f"{prefix}-replace",
    )
    company_batches_merge = chunk_bulk_operations(
        "company_bulk_upsert",
        company_restore_merge_true,
        base_args={"mode": "update_only", "merge_properties": True, "merge_contacts": False},
        workspace_id=resolved_ws_id,
        batch_size=batch_size,
        request_prefix=f"{prefix}-merge",
    )
    all_company_batches = company_batches_replace + company_batches_merge

    workspace_verification: dict[str, Any] | None = None
    execution: dict[str, Any] | None = None

    if apply:
        assert destination is not None and resolved_ws_id is not None
        required_tools: list[str] = []
        if contact_batches:
            required_tools.append("contact_bulk_upsert")
        if all_company_batches:
            required_tools.append("company_bulk_upsert")
        if not required_tools:
            required_tools.append("identity")

        if client_factory is not None:
            client = client_factory(destination)
        else:
            token = load_agent_token(token_env, environ=environ)
            client = McpClient(destination, token=token, timeout=rpc_timeout, retries=rpc_retries)

        workspace_verification = client.verify_workspace_and_tools(
            workspace_id=resolved_ws_id,
            required_tools=required_tools,
            require_write=bool(contact_batches or all_company_batches),
            expect_agent=expect_agent,
            expect_workspace_name=expect_workspace_name,
            allow_restricted_live=allow_restricted_live,
        )

        contact_results: list[dict[str, Any]] = []
        for batch in contact_batches:
            call_args = dict(batch["arguments"])
            call_args.pop("workspace_id", None)
            resp = client.call_tool(
                "contact_bulk_upsert",
                call_args,
                workspace_id=resolved_ws_id,
                retry_transient=True,
            )
            contact_results.append({
                "batch_index": batch["batch_index"],
                "request_id": batch["request_id"],
                "summary": resp.get("summary", {}),
                "results": resp.get("results", []),
            })

        company_results: list[dict[str, Any]] = []
        for batch in all_company_batches:
            call_args = dict(batch["arguments"])
            call_args.pop("workspace_id", None)
            resp = client.call_tool(
                "company_bulk_upsert",
                call_args,
                workspace_id=resolved_ws_id,
                retry_transient=True,
            )
            company_results.append({
                "batch_index": batch["batch_index"],
                "request_id": batch["request_id"],
                "summary": resp.get("summary", {}),
                "results": resp.get("results", []),
            })

        execution = {
            "applied_at": _utc_now_iso(),
            "contacts_summary": _aggregate_batch_summaries(contact_results),
            "companies_summary": _aggregate_batch_summaries(company_results),
            "contact_batches": contact_results,
            "company_batches": company_results,
        }

    writes_performed = bool(
        execution and (execution["contact_batches"] or execution["company_batches"])
    )

    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at": _utc_now_iso(),
        "source_report": str(path),
        "mode": "applied" if apply else "offline_preview",
        "writes_performed": writes_performed,
        "automatic_restoration": False,
        "workspace": workspace_verification,
        "ambiguous_operations": ambiguous_operations,
        "planned_operations": {
            "contact_items": len(contact_items),
            "company_items": len(company_restore_merge_false) + len(company_restore_merge_true),
            "suppress_created": suppress_created,
            "archive_created_companies": archive_created_companies,
            "created_contacts_needing_operator_deletion": len(reversal.get("created_contacts", [])),
            "created_companies_needing_operator_deletion": len(reversal.get("created_companies", [])),
        },
        "limitations": reversal.get("limitations", []),
        "execution": execution,
    }


# ---------------------------------------------------------------------------
# Human-Friendly Text Formatting
# ---------------------------------------------------------------------------


def format_import_summary(report: dict[str, Any]) -> str:
    lines: list[str] = []
    mode_label = {
        "offline_preview": "OFFLINE PREVIEW (no network calls, no writes)",
        "live_dry_run": "LIVE DRY-RUN (read-only reconciliation, no writes)",
        "apply_in_progress": "APPLY IN PROGRESS (durable checkpoint)",
        "partial_failure": "PARTIAL FAILURE (no automatic restoration performed)",
        "interrupted": "INTERRUPTED (no automatic restoration performed)",
        "applied": "APPLIED (bounded MCP writes executed)",
    }.get(report["mode"], report["mode"])
    lines.append(f"Harksome Customer Data Import — {mode_label}")
    lines.append(f"Marketing consent policy: {report['marketing_consent_policy']}")

    ws = report.get("workspace")
    if ws:
        ws_label = f"{ws['workspace_id']} ({ws['workspace_name']})" if ws.get("workspace_name") else ws["workspace_id"]
        lines.append(
            f"Workspace: {ws_label} | Agent: {ws['agent_name']} ({ws['agent_id']}) | "
            f"Transport: {ws['transport']} | can_write={ws['can_write']}"
        )

    pf = report["preflight"]
    rec = report["reconciliation"]

    if pf.get("contacts"):
        c_sum = pf["contacts"]["summary"]
        c_map = pf["contacts"]["mapping"]
        lines.append("")
        lines.append(f"Contacts ({pf['contacts']['file']}):")
        lines.append(
            f"  Rows: {c_sum['input_rows']} input | {c_sum['valid_rows']} valid | {c_sum['error_rows']} errors | "
            f"{c_sum['missing_email_rows']} missing-email (suppressed) | "
            f"{c_sum['suppressed_rows']} suppressed total"
        )
        lines.append(
            f"  Duplicates: {c_sum['exact_duplicates_collapsed']} collapsed | "
            f"{c_sum['conflicting_duplicates']} conflicts"
        )
        if c_sum["marketing_consent_ignored_rows"] or c_sum["marketing_consent_optout_enforced_rows"]:
            lines.append(
                f"  Consent columns: {c_sum['marketing_consent_ignored_rows']} row(s) opt-in ignored (not subscribed); "
                f"{c_sum['marketing_consent_optout_enforced_rows']} explicit opt-out(s) enforced as suppressed"
            )
        lines.append(f"  Mapped headers: {len(c_map['mapped'])} | Unmapped: {', '.join(c_map['unmapped']) or 'none'}")
        lines.append(f"  Reconciliation actions: {json.dumps(rec['contacts']['action_counts'], sort_keys=True)}")
        lines.append(f"  Planned MCP batches: {len(report['batches']['contacts'])}")

    if pf.get("companies"):
        co_sum = pf["companies"]["summary"]
        co_map = pf["companies"]["mapping"]
        lines.append("")
        lines.append(f"Companies ({pf['companies']['file']}):")
        lines.append(
            f"  Rows: {co_sum['input_rows']} input | {co_sum['valid_rows']} valid | {co_sum['error_rows']} errors | "
            f"Duplicates: {co_sum['exact_duplicates_collapsed']} collapsed, {co_sum['conflicting_duplicates']} conflicts"
        )
        lines.append(f"  Mapped headers: {len(co_map['mapped'])} | Unmapped: {', '.join(co_map['unmapped']) or 'none'}")
        lines.append(f"  Reconciliation actions: {json.dumps(rec['companies']['action_counts'], sort_keys=True)}")
        lines.append(f"  Planned MCP batches: {len(report['batches']['companies'])}")

    cl = rec["cross_links"]
    if cl["matched_count"] or cl["unmatched_company_references"] or cl["ambiguous_company_matches"]:
        lines.append("")
        lines.append(
            f"Contact-Company Reconciliation: {cl['matched_count']} matched | "
            f"{len(cl['unmatched_company_references'])} unmatched company names | "
            f"{len(cl['ambiguous_company_matches'])} ambiguous | "
            f"{cl['free_email_domains_skipped']} free-email domains skipped"
        )

    if report.get("execution"):
        ex = report["execution"]
        lines.append("")
        lines.append(f"Applied contacts: {json.dumps(ex['contacts_summary'], sort_keys=True)}")
        lines.append(f"Applied companies: {json.dumps(ex['companies_summary'], sort_keys=True)}")

    rev = report["reversal"]
    lines.append("")
    lines.append(
        f"Reversible rollback summary: {len(rev['contact_updates_to_restore'])} contact update(s) restorable, "
        f"{len(rev['company_updates_to_restore'])} company update(s) restorable, "
        f"{len(rev['created_contacts'])} created contact(s), {len(rev['created_companies'])} created company/ies."
    )
    recovery = report.get("recovery")
    if isinstance(recovery, dict):
        if recovery.get("checkpoint_path"):
            lines.append(f"Durable recovery checkpoint: {recovery['checkpoint_path']}")
        if recovery.get("ambiguous_batches"):
            lines.append(
                f"WARNING: {len(recovery['ambiguous_batches'])} ambiguous in-flight batch(es) require "
                "workspace inspection before retrying or reverting (no automatic restoration performed)."
            )
    if pf["blocking_error_count"]:
        lines.append(f"Blocking errors: {pf['blocking_error_count']} (inspect --report JSON for row details)")
    if not report["writes_performed"]:
        lines.append("Next step: inspect the report; to apply writes, pass --apply --destination <URL> --workspace-id <UUID>.")
    return "\n".join(lines)


def format_export_summary(archive: dict[str, Any]) -> str:
    ws = archive["workspace"]
    counts = archive["counts"]
    ws_label = f"{ws['workspace_id']} ({ws['workspace_name']})" if ws.get("workspace_name") else ws["workspace_id"]
    lines = [
        "Harksome Customer Data Export (read-only paginated MCP)",
        f"Workspace: {ws_label} | Agent: {ws['agent_name']} ({ws['agent_id']}) | Transport: {ws['transport']}",
        f"Contacts exported: {counts['contacts']} ({counts['contact_pages']} page(s))",
        f"Companies exported: {counts['companies']} ({counts['company_pages']} page(s))",
    ]
    if archive.get("files_written"):
        lines.append("Files written:")
        for kind, path in sorted(archive["files_written"].items()):
            lines.append(f"  {kind}: {path}")
    return "\n".join(lines)


def format_revert_summary(result: dict[str, Any]) -> str:
    mode_label = "APPLIED" if result["writes_performed"] else "OFFLINE PREVIEW (no writes)"
    ops = result["planned_operations"]
    lines = [
        f"Harksome Customer Data Revert — {mode_label}",
        f"Source report: {result['source_report']}",
        f"Planned compensating items: {ops['contact_items']} contact(s), {ops['company_items']} company/ies",
        f"Created records in report: {ops['created_contacts_needing_operator_deletion']} contact(s), "
        f"{ops['created_companies_needing_operator_deletion']} company/ies",
    ]
    if result.get("ambiguous_operations"):
        lines.append(
            f"WARNING: Source checkpoint has {len(result['ambiguous_operations'])} ambiguous batch(es) "
            "whose server outcome was uncertain at interruption; verify live workspace state before reverting."
        )
    if result.get("execution"):
        ex = result["execution"]
        lines.append(f"Reverted contacts: {json.dumps(ex['contacts_summary'], sort_keys=True)}")
        lines.append(f"Reverted companies: {json.dumps(ex['companies_summary'], sort_keys=True)}")
    for lim in result.get("limitations", []):
        lines.append(f"Note: {lim}")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# CLI Argument Parser & Entry Point
# ---------------------------------------------------------------------------


def _add_shared_mcp_args(parser: argparse.ArgumentParser, *, required_destination: bool = False) -> None:
    parser.add_argument(
        "--destination",
        default=None,
        required=required_destination,
        help="Explicit Harksome MCP destination (https://<host>/mcp, bare hostname, or http://127.0.0.1:<port>/mcp)",
    )
    parser.add_argument(
        "--workspace-id",
        default=None,
        required=required_destination,
        help="Explicit target Harksome workspace UUID",
    )
    parser.add_argument("--expect-agent", default=None, help="Optional expected agent UUID")
    parser.add_argument("--expect-workspace-name", default=None, help="Optional expected workspace display name")
    parser.add_argument(
        "--token-env",
        default=DEFAULT_TOKEN_ENV,
        help=f"Environment variable holding the single-agent bearer token (default {DEFAULT_TOKEN_ENV})",
    )
    parser.add_argument(
        "--rpc-retries",
        type=int,
        default=DEFAULT_RPC_RETRIES,
        help=f"Transient MCP retry limit (0-10, default {DEFAULT_RPC_RETRIES})",
    )
    parser.add_argument(
        "--rpc-timeout",
        type=int,
        default=DEFAULT_RPC_TIMEOUT,
        help=f"Per-request MCP timeout in seconds (5-120, default {DEFAULT_RPC_TIMEOUT})",
    )


def _add_shared_import_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--contacts", type=Path, default=None, help="Path to contacts CSV")
    parser.add_argument("--companies", type=Path, default=None, help="Path to companies CSV")
    parser.add_argument("--mapping", type=Path, default=None, help="Optional JSON header mapping file")
    parser.add_argument(
        "--map-contact",
        action="append",
        default=[],
        metavar="HEADER=FIELD",
        help="Override one contact CSV header mapping (repeatable)",
    )
    parser.add_argument(
        "--map-company",
        action="append",
        default=[],
        metavar="HEADER=FIELD",
        help="Override one company CSV header mapping (repeatable)",
    )
    parser.add_argument(
        "--source",
        default=DEFAULT_SOURCE,
        help=f"Provenance source tag for imported contacts (default {DEFAULT_SOURCE})",
    )
    parser.add_argument(
        "--mode",
        choices=sorted(_VALID_MODES),
        default="upsert",
        help="Upsert mode passed to contact_bulk_upsert / company_bulk_upsert (default upsert)",
    )
    parser.add_argument(
        "--overwrite-fields",
        action="store_true",
        help="Overwrite non-empty existing contact fields (default fills blank fields only)",
    )
    parser.add_argument(
        "--allow-alias-updates",
        action="store_true",
        help="Allow updates on contacts matched via a merged duplicate alias (default leaves unchanged)",
    )
    parser.add_argument(
        "--replace-properties",
        action="store_true",
        help="Replace existing company properties instead of merging (sets merge_properties=false)",
    )
    parser.add_argument(
        "--replace-contacts",
        action="store_true",
        help="Replace existing company contact_ids instead of merging (sets merge_contacts=false)",
    )
    parser.add_argument(
        "--append-extra-to-notes",
        action="store_true",
        help="Append recognized extra contact context columns (job title, phone, etc.) into notes",
    )
    parser.add_argument(
        "--company-extra-to-attributes",
        action="store_true",
        help="Map non-reserved unmapped company columns into company attributes",
    )
    parser.add_argument(
        "--no-link-contacts",
        action="store_true",
        help="Do not link matched contact UUIDs onto companies during combined import",
    )
    parser.add_argument(
        "--batch-size",
        type=int,
        default=DEFAULT_BATCH_SIZE,
        help=f"Maximum items per bounded MCP bulk call (1-{MAX_BULK_ITEMS}, default {DEFAULT_BATCH_SIZE})",
    )
    parser.add_argument(
        "--request-prefix",
        default=None,
        help="Optional prefix for deterministic idempotent batch request_id keys",
    )
    parser.add_argument(
        "--reconcile-live",
        action="store_true",
        help="Read-only live reconciliation against destination workspace (no writes)",
    )
    parser.add_argument(
        "--page-size",
        type=int,
        default=DEFAULT_EXPORT_PAGE_SIZE,
        help=f"Page size for live snapshot export (1-{MAX_EXPORT_LIMIT}, default {DEFAULT_EXPORT_PAGE_SIZE})",
    )
    parser.add_argument(
        "--max-pages",
        type=int,
        default=DEFAULT_MAX_EXPORT_PAGES,
        help=f"Maximum export pages during live reconciliation (default {DEFAULT_MAX_EXPORT_PAGES})",
    )
    parser.add_argument(
        "--report",
        type=Path,
        default=None,
        help="Optional path to write the full JSON reversible dry-run/apply report (0600 atomic write)",
    )
    parser.add_argument(
        "--format",
        choices=("text", "json"),
        default="text",
        help="Stdout output format (default text)",
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="customer_data.py",
        description=(
            "Safe, stdlib-only Harksome customer data migration tool: offline preflight/mapping/"
            "reconciliation with reversible dry-run reports, explicit-apply bounded MCP imports, "
            "paginated exports, and safe compensating rollbacks. No credentials in CLI arguments."
        ),
    )
    sub = parser.add_subparsers(dest="command", required=True)

    # 1. preflight (strictly read-only; no --apply flag)
    p_pf = sub.add_parser(
        "preflight",
        help="Read-only CSV preflight, mapping, reconciliation, and reversible dry-run report (offline by default)",
    )
    _add_shared_import_args(p_pf)
    _add_shared_mcp_args(p_pf, required_destination=False)

    # 2. import (offline preview by default; writes require --apply --destination --workspace-id)
    p_imp = sub.add_parser(
        "import",
        help="Preview (offline default) or apply (--apply) bounded MCP contact/company CSV imports",
    )
    _add_shared_import_args(p_imp)
    _add_shared_mcp_args(p_imp, required_destination=False)
    p_imp.add_argument(
        "--apply",
        action="store_true",
        help="Execute writes over MCP (requires explicit --destination and --workspace-id)",
    )
    p_imp.add_argument(
        "--allow-restricted-live",
        action="store_true",
        help="Explicitly confirm writes to a workspace reporting external_delivery=true",
    )
    p_imp.add_argument(
        "--skip-invalid",
        action="store_true",
        help="During --apply, skip rows with preflight/reconciliation errors instead of aborting",
    )
    p_imp.add_argument(
        "--checkpoint",
        type=Path,
        default=None,
        help=(
            "Explicit durable checkpoint/undo JSON path for --apply (defaults to --report when set, "
            "or a 0600 file in .local/harksome-recovery/ otherwise)"
        ),
    )

    # 3. export (read-only paginated export)
    p_exp = sub.add_parser(
        "export",
        help="Read-only paginated MCP export of workspace contacts and/or companies to CSV/JSON",
    )
    _add_shared_mcp_args(p_exp, required_destination=True)
    p_exp.add_argument("--entity", choices=("contacts", "companies", "both"), default="both")
    p_exp.add_argument("--contacts-out", type=Path, default=None, help="Output path for contacts CSV")
    p_exp.add_argument("--companies-out", type=Path, default=None, help="Output path for companies CSV")
    p_exp.add_argument("--json-out", type=Path, default=None, help="Output path for full JSON archive")
    p_exp.add_argument(
        "--page-size",
        type=int,
        default=DEFAULT_EXPORT_PAGE_SIZE,
        help=f"Export page limit (1-{MAX_EXPORT_LIMIT}, default {DEFAULT_EXPORT_PAGE_SIZE})",
    )
    p_exp.add_argument(
        "--max-pages",
        type=int,
        default=DEFAULT_MAX_EXPORT_PAGES,
        help=f"Maximum pages per entity (default {DEFAULT_MAX_EXPORT_PAGES})",
    )
    p_exp.add_argument("--query", default=None, help="Optional search query filter")
    p_exp.add_argument(
        "--suppressed",
        choices=("true", "false"),
        default=None,
        help="Optional suppressed filter for contact_export",
    )
    p_exp.add_argument("--stage", default=None, help="Optional stage filter for company_export")
    p_exp.add_argument("--updated-since", default=None, help="Optional RFC 3339 updated_since filter")
    p_exp.add_argument("--include-aliases", action="store_true", help="Include merged alias contacts in export")
    p_exp.add_argument("--no-details", action="store_true", help="Omit topics/addresses/record_ids on contact_export")
    p_exp.add_argument("--format", choices=("text", "json"), default="text")

    # 4. revert (offline preview by default; compensating MCP rollback with --apply)
    p_rev = sub.add_parser(
        "revert",
        help="Preview (offline default) or apply safe compensating rollback actions from a saved report",
    )
    p_rev.add_argument("--report", type=Path, required=True, help="Saved import report JSON path")
    p_rev.add_argument("--out-report", type=Path, default=None, help="Optional output path for revert result JSON")
    p_rev.add_argument(
        "--apply",
        action="store_true",
        help="Execute compensating MCP writes (requires explicit --destination and --workspace-id)",
    )
    p_rev.add_argument(
        "--allow-restricted-live",
        action="store_true",
        help="Explicitly confirm writes to a workspace reporting external_delivery=true",
    )
    p_rev.add_argument(
        "--allow-ambiguous-partial",
        action="store_true",
        help=(
            "During revert --apply, allow reverting confirmed accepted batches from a partial report "
            "that also flags ambiguous in-flight batches (after manual workspace verification)"
        ),
    )
    p_rev.add_argument(
        "--suppress-created",
        action="store_true",
        help="Suppress newly created contacts from the report to halt outreach eligibility immediately",
    )
    p_rev.add_argument(
        "--archive-created-companies",
        action="store_true",
        help="Mark newly created companies stage='archived' and clear linked contact_ids",
    )
    p_rev.add_argument(
        "--batch-size",
        type=int,
        default=DEFAULT_BATCH_SIZE,
        help=f"Maximum items per bounded MCP call (1-{MAX_BULK_ITEMS}, default {DEFAULT_BATCH_SIZE})",
    )
    p_rev.add_argument("--request-prefix", default=None, help="Optional prefix for revert request_id keys")
    _add_shared_mcp_args(p_rev, required_destination=False)
    p_rev.add_argument("--format", choices=("text", "json"), default="text")

    # 5. check-workspace (read-only identity + tool verification)
    p_chk = sub.add_parser(
        "check-workspace",
        help="Read-only verification of workspace identity, permissions, and batch/export MCP tools",
    )
    _add_shared_mcp_args(p_chk, required_destination=True)
    p_chk.add_argument(
        "--require-write",
        action="store_true",
        help="Also verify write capability and active subscription",
    )
    p_chk.add_argument(
        "--allow-restricted-live",
        action="store_true",
        help="Allow restricted-live transport when --require-write is set",
    )
    p_chk.add_argument("--format", choices=("text", "json"), default="text")

    return parser


def _validate_common_bounds(args: argparse.Namespace) -> None:
    if hasattr(args, "rpc_retries") and not (0 <= args.rpc_retries <= 10):
        raise ValidationError("--rpc-retries must be between 0 and 10")
    if hasattr(args, "rpc_timeout") and not (5 <= args.rpc_timeout <= 120):
        raise ValidationError("--rpc-timeout must be between 5 and 120")
    if hasattr(args, "batch_size") and not (1 <= args.batch_size <= MAX_BULK_ITEMS):
        raise ValidationError(f"--batch-size must be between 1 and {MAX_BULK_ITEMS}")
    if hasattr(args, "page_size") and not (1 <= args.page_size <= MAX_EXPORT_LIMIT):
        raise ValidationError(f"--page-size must be between 1 and {MAX_EXPORT_LIMIT}")
    if hasattr(args, "max_pages") and not (1 <= args.max_pages <= 5000):
        raise ValidationError("--max-pages must be between 1 and 5000")
    if hasattr(args, "token_env"):
        validate_token_env_name(args.token_env)


def main(argv: list[str] | None = None) -> int:
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    active_secrets = collect_active_secrets()
    try:
        check_cli_arguments_for_secrets(raw_argv, secrets=active_secrets)
        parser = build_parser()
        args = parser.parse_args(raw_argv)
        _validate_common_bounds(args)

        token_env = getattr(args, "token_env", DEFAULT_TOKEN_ENV)
        active_secrets = collect_active_secrets(token_env)
        check_cli_arguments_for_secrets(raw_argv, secrets=active_secrets)

        if args.command in ("preflight", "import"):
            is_apply = bool(getattr(args, "apply", False))
            contact_ov = parse_cli_mapping_overrides(
                args.map_contact, allowed_targets=CONTACT_CANONICAL_FIELDS, entity="contact"
            )
            company_ov = parse_cli_mapping_overrides(
                args.map_company, allowed_targets=COMPANY_CANONICAL_FIELDS, entity="company"
            )
            if args.report is not None and os.path.lexists(args.report):
                raise PolicyError("Report already exists. Preserve the original and choose a new path.")
            effective_checkpoint: Path | None = None
            if is_apply:
                explicit_cp = getattr(args, "checkpoint", None)
                if explicit_cp is not None:
                    effective_checkpoint = explicit_cp
                elif args.report is not None:
                    effective_checkpoint = args.report
                else:
                    effective_checkpoint = _default_recovery_checkpoint_path(args.workspace_id)
            try:
                report = build_import_report(
                    contacts_path=args.contacts,
                    companies_path=args.companies,
                    mapping_path=args.mapping,
                    contact_overrides=contact_ov,
                    company_overrides=company_ov,
                    source=args.source,
                    mode=args.mode,
                    overwrite_fields=args.overwrite_fields,
                    allow_alias_updates=args.allow_alias_updates,
                    merge_properties=not args.replace_properties,
                    merge_contacts=not args.replace_contacts,
                    append_extra_to_notes=args.append_extra_to_notes,
                    company_extra_to_attributes=args.company_extra_to_attributes,
                    link_contacts=not args.no_link_contacts,
                    batch_size=args.batch_size,
                    request_prefix=args.request_prefix,
                    apply=is_apply,
                    reconcile_live=args.reconcile_live,
                    destination=args.destination,
                    workspace_id=args.workspace_id,
                    expect_agent=args.expect_agent,
                    expect_workspace_name=args.expect_workspace_name,
                    allow_restricted_live=bool(getattr(args, "allow_restricted_live", False)),
                    skip_invalid=bool(getattr(args, "skip_invalid", False)),
                    token_env=token_env,
                    page_size=args.page_size,
                    max_pages=args.max_pages,
                    rpc_retries=args.rpc_retries,
                    rpc_timeout=args.rpc_timeout,
                    checkpoint_path=effective_checkpoint,
                    secrets=active_secrets,
                )
            except PartialApplyError as exc:
                if (
                    args.report is not None
                    and exc.report is not None
                    and (effective_checkpoint is None or Path(args.report) != Path(effective_checkpoint))
                ):
                    with contextlib.suppress(OSError, PolicyError):
                        _persist_checkpoint(args.report, exc.report, secrets=active_secrets, exclusive=True)
                raise
            if args.report is not None and (
                effective_checkpoint is None or Path(args.report) != Path(effective_checkpoint)
            ):
                report_json = json.dumps(report, indent=2, sort_keys=True, ensure_ascii=False) + "\n"
                _atomic_write_text(args.report, report_json, secrets=active_secrets, exclusive=True)
            output = (
                json.dumps(report, indent=2, sort_keys=True, ensure_ascii=False)
                if args.format == "json"
                else format_import_summary(report)
            )
            assert_no_secrets_in_text(output, active_secrets)
            print(output)
            return 0

        if args.command == "export":
            if (
                args.format == "text"
                and args.contacts_out is None
                and args.companies_out is None
                and args.json_out is None
            ):
                raise ValidationError(
                    "Specify at least one output path (--contacts-out, --companies-out, --json-out) "
                    "or pass --format json"
                )
            suppressed_opt = None
            if args.suppressed == "true":
                suppressed_opt = True
            elif args.suppressed == "false":
                suppressed_opt = False
            archive = run_export(
                destination=args.destination,
                workspace_id=args.workspace_id,
                entity=args.entity,
                contacts_out=args.contacts_out,
                companies_out=args.companies_out,
                json_out=args.json_out,
                page_size=args.page_size,
                max_pages=args.max_pages,
                query=args.query,
                suppressed=suppressed_opt,
                stage=args.stage,
                updated_since=args.updated_since,
                include_aliases=args.include_aliases,
                include_details=not args.no_details,
                expect_agent=args.expect_agent,
                expect_workspace_name=args.expect_workspace_name,
                token_env=token_env,
                rpc_retries=args.rpc_retries,
                rpc_timeout=args.rpc_timeout,
                secrets=active_secrets,
            )
            output = (
                json.dumps(archive, indent=2, sort_keys=True, ensure_ascii=False)
                if args.format == "json"
                else format_export_summary(archive)
            )
            assert_no_secrets_in_text(output, active_secrets)
            print(output)
            return 0

        if args.command == "revert":
            res = run_revert(
                report_path=args.report,
                apply=args.apply,
                destination=args.destination,
                workspace_id=args.workspace_id,
                expect_agent=args.expect_agent,
                expect_workspace_name=args.expect_workspace_name,
                allow_restricted_live=args.allow_restricted_live,
                allow_ambiguous_partial=args.allow_ambiguous_partial,
                suppress_created=args.suppress_created,
                archive_created_companies=args.archive_created_companies,
                batch_size=args.batch_size,
                request_prefix=args.request_prefix,
                token_env=token_env,
                rpc_retries=args.rpc_retries,
                rpc_timeout=args.rpc_timeout,
            )
            if args.out_report is not None:
                res_json = json.dumps(res, indent=2, sort_keys=True, ensure_ascii=False) + "\n"
                _atomic_write_text(args.out_report, res_json, secrets=active_secrets)
            output = (
                json.dumps(res, indent=2, sort_keys=True, ensure_ascii=False)
                if args.format == "json"
                else format_revert_summary(res)
            )
            assert_no_secrets_in_text(output, active_secrets)
            print(output)
            return 0

        if args.command == "check-workspace":
            token = load_agent_token(token_env)
            active_secrets = collect_active_secrets(token_env, loaded_token=token)
            client = McpClient(
                args.destination,
                token=token,
                timeout=args.rpc_timeout,
                retries=args.rpc_retries,
            )
            required = ["contact_export", "company_export"]
            if args.require_write:
                required.extend(["contact_bulk_upsert", "company_bulk_upsert"])
            verified = client.verify_workspace_and_tools(
                workspace_id=args.workspace_id,
                required_tools=required,
                require_write=args.require_write,
                expect_agent=args.expect_agent,
                expect_workspace_name=args.expect_workspace_name,
                allow_restricted_live=args.allow_restricted_live,
            )
            output = (
                json.dumps(verified, indent=2, sort_keys=True, ensure_ascii=False)
                if args.format == "json"
                else (
                    f"Verified workspace {verified['workspace_id']}"
                    + (f" ({verified['workspace_name']})" if verified.get("workspace_name") else "")
                    + f" | agent={verified['agent_name']} ({verified['agent_id']})"
                    + f" | transport={verified['transport']}"
                    + f" | can_write={verified['can_write']}"
                    + f" | subscription_active={verified['subscription_active']}"
                    + f" | tools={','.join(verified['verified_tools'])}"
                )
            )
            assert_no_secrets_in_text(output, active_secrets)
            print(output)
            return 0

        raise ValidationError(f"Unknown command: {args.command}")
    except PartialApplyError as exc:
        safe_err = redact_secrets(str(exc), active_secrets)
        print(f"Error: {safe_err}", file=sys.stderr)
        return 130 if exc.interrupted else 2
    except CustomerDataError as exc:
        safe_err = redact_secrets(str(exc), active_secrets)
        print(f"Error: {safe_err}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
