# Multi-Tenant Resend Routing

Harksome routes real opt-in email newsletters per workspace using a server-only configuration map (`COMET_RESEND_TENANTS`) paired with per-workspace verified sending domains in `workspace_sender_domains`. Transactional sign-in mail and existing single-workspace deployments remain strictly separate and backward compatible.

All real outbound delivery is **OFF by default** and fails closed on missing, unknown, unverified, or malformed configuration. No provider credentials or environment variable names are ever stored in PostgreSQL or exposed to browsers or MCP clients.

## Separation of Mail Flows

| Flow | Server configuration | Isolation boundary |
|---|---|---|
| Transactional auth mail (`login.rs`) | `COMET_RESEND_DELIVERY=enabled`, `COMET_RESEND_API_KEY`, `COMET_RESEND_FROM` | Fixed sign-in purpose only; never reads `COMET_RESEND_TENANTS`; tenant routes cannot claim `COMET_RESEND_FROM`'s domain or reuse `COMET_RESEND_API_KEY`. |
| Multi-tenant newsletters (`COMET_RESEND_TENANTS`) | `COMET_RESEND_DELIVERY=enabled`, `COMET_PUBLIC_URL`, `COMET_RESEND_TENANTS`, per-workspace `env:` secret vars | Each workspace has its own `api_key_ref`, verified/authorized sender or domain, webhook secret reference, delivery switch, broadcast switch, and optional test recipient. |
| Legacy single-workspace newsletters | `COMET_RESEND_DELIVERY=enabled`, `COMET_RESEND_API_KEY`, `COMET_RESEND_FROM`, `COMET_NEWSLETTER_WORKSPACE`, `COMET_RESEND_WEBHOOK_SECRET`, `COMET_PUBLIC_URL` | Preserved unchanged when `COMET_NEWSLETTER_WORKSPACE` is set and does not collide with `COMET_RESEND_TENANTS`. |

## Server-Only Configuration Contract

### Global Switches and Origin

| Variable | Required value | Role |
|---|---|---|
| `COMET_RESEND_DELIVERY` | Literal `enabled` | Master switch for Resend authorization and dispatch across all workspaces. Default OFF. |
| `COMET_NEWSLETTER_BROADCASTS` | Literal `enabled` | Global switch required in addition to per-workspace `broadcasts_enabled: true` for non-test subscriber sends. Default OFF and completely independent of `COMET_PROSPECT_OUTREACH`. |
| `COMET_PUBLIC_URL` | Public `https://` origin (or loopback `http://127.0.0.1\|localhost\|[::1]` in local tests) | Base origin used for RFC 8058 unsubscribe links `{COMET_PUBLIC_URL}/unsubscribe/{unsub_token}`. |
| `COMET_RESEND_TENANTS` | JSON object mapping exact 36-char non-nil workspace UUIDs to route objects (max 256 KiB, max 256 workspaces) | Server-only multi-tenant routing map. Unknown fields and duplicate workspace keys fail closed. |

### `COMET_RESEND_TENANTS` Route Object Schema

Every key in the JSON object must be a unique, canonical 36-character non-nil workspace UUID. Unknown fields are rejected (`deny_unknown_fields`).

| Field | Type | Default | Constraints |
|---|---|---|---|
| `enabled` | boolean | `false` | Per-workspace outbound delivery switch. Requires `COMET_RESEND_DELIVERY=enabled` as well. Webhooks and unsubscribes remain available while `enabled` is `false` so prior deliveries can still reconcile. |
| `api_key_ref` | string | Required | Server-only env reference (`env:COMET_RESEND_*` or `env:RESEND_*`). Must be unique per workspace. Target env var must hold a valid `re_` Resend API key. |
| `webhook_secret_ref` | string | Required | Server-only env reference (`env:COMET_RESEND_*` or `env:RESEND_*`). Must differ from `api_key_ref`. Target env var must hold a high-entropy `whsec_<base64>` Svix secret. Multiple workspaces on one Resend account may share a dedicated `webhook_secret_ref`. |
| `domains_key_ref` | string | Omitted | Optional server-only env reference (`env:COMET_RESEND_*` or `env:RESEND_*`) for `sender_setup` domain registration/verification. Must differ from `api_key_ref` and `webhook_secret_ref`. When omitted, `sender_setup` falls back to global `COMET_RESEND_DOMAINS_KEY` (or draft mode if unset). When set and missing/invalid, `sender_setup` fails closed without falling back. |
| `from` | string | Omitted | Optional exact bare ASCII email address (`addr@domain`, normalized lowercase). Rejected if on `localhost` or on the platform `COMET_RESEND_FROM` domain. Required when `require_verified_domain` is `false`. |
| `domain` | string | Omitted | Optional exact DNS sending domain (normalized lowercase). Rejected if `localhost`, on the platform `COMET_RESEND_FROM` domain, colliding with another workspace's pinned domain, or inconsistent with `from`. |
| `require_verified_domain` | boolean | `true` | Ties routing to a live `status = 'verified'` row in `workspace_sender_domains` (`reserved = true`, valid `provider_domain_id`, non-null `verified_at`). Set `false` only when the operator statically verifies and pins `from` outside `sender_setup`. |
| `broadcasts_enabled` | boolean | `false` | Per-workspace broadcast opt-in. Non-test subscribers are allowed only when BOTH `COMET_NEWSLETTER_BROADCASTS=enabled` AND `broadcasts_enabled: true` hold at authorization and at dispatch. |
| `test_recipient` | string | Omitted | Optional single exact bare email address (no wildcards, no multiple addresses). Sole recipient allowed for this workspace when broadcasts are not enabled. Never inherited from global `COMET_NEWSLETTER_TEST_RECIPIENT`. |

### Server-Only Secret Reference Rules

All `*_ref` fields must use the `env:<VAR_NAME>` format:

- Raw secrets (`re_...`, `whsec_...`) inline in `COMET_RESEND_TENANTS` are rejected.
- `<VAR_NAME>` must be uppercase ASCII (`[A-Z][A-Z0-9_]*`, max 96 bytes) starting with `COMET_RESEND_` or `RESEND_` with a non-empty suffix, ensuring local watcher and E2E environment scrubbers strip them automatically.
- Reserved global/transactional variables cannot be referenced in `COMET_RESEND_TENANTS`:
  - `COMET_RESEND_API_KEY`
  - `COMET_RESEND_DOMAINS_KEY`
  - `COMET_RESEND_WEBHOOK_SECRET`
  - `COMET_RESEND_DELIVERY`
  - `COMET_RESEND_FROM`
  - `COMET_RESEND_TENANTS`
- Structural errors in `COMET_RESEND_TENANTS` (malformed JSON, unknown fields, duplicate workspace UUIDs, overlapping domains, duplicate `api_key_ref`, platform domain collision, or collision with `COMET_NEWSLETTER_WORKSPACE`) fail closed across the entire tenant map while keeping transactional sign-in mail (`ResendConfig::from_env`) unaffected.
- A missing or invalid value in one workspace's referenced secret env var fails closed for **that workspace only**, without affecting other valid workspaces or leaking secret material in errors or `Debug` output.

## Domain Setup Tie-In (`workspace_sender_domains`)

Self-service Resend domain onboarding (`sender_status`, `sender_save_domain`, `sender_verify_domain` in `src/sender_setup.rs`) ties directly into eligible multi-tenant routing:

1. Workspace owners/admins save and verify their domain in `workspace_sender_domains`.
2. `sender_setup` blocks the platform `COMET_RESEND_FROM` domain, blocks domains reserved by another workspace in `workspace_sender_domains` or statically pinned to another workspace in `COMET_RESEND_TENANTS`, and enforces any `domain`/`from` pinned on the workspace's own route.
3. When `domains_key_ref` is configured for a workspace, `sender_setup` uses that dedicated server-side key (never falling back to `api_key_ref` or `COMET_RESEND_API_KEY`).
4. Verifying a domain **never enables delivery switches on its own**. A workspace becomes eligible to authorize and dispatch only when BOTH:
   - The server-only route in `COMET_RESEND_TENANTS` is enabled with valid resolved `api_key_ref`, `webhook_secret_ref`, `COMET_PUBLIC_URL`, and broadcast/test-recipient gates; AND
   - When `require_verified_domain` is `true` (default), `workspace_sender_domains` has `status = 'verified'`, `reserved = true`, `provider_domain_id IS NOT NULL`, and `verified_at IS NOT NULL` matching any route-pinned `domain`/`from`.
5. Migration `migrations/0035_tenant_resend.sql` enables tenant RLS on `workspace_sender_domains` with read-only `SELECT` granted to `comet_tenant_role()` (and zero tenant grants on `sender_domain_claims`) so tenant-scoped CRM transactions (`newsletter_authorize`, `newsletter_report`, `outreach::snapshot`) enforce verified domain status under RLS without granting write access or cross-tenant visibility.
6. If domain verification is later revoked or fails (`status <> 'verified'`), `broadcast::tick` fails closed at dispatch without claiming or contacting Resend.

## Authorization, Dispatch & Recipient Gates

- **Authorization (`newsletter_authorize`, human owner only)**:
  - Rejects unknown, disabled, misconfigured, or unverified workspaces.
  - Requires either `(COMET_NEWSLETTER_BROADCASTS=enabled && tenant.broadcasts_enabled)` or a configured `tenant.test_recipient`.
  - Persists authorization-time broadcast consent (`broadcast_editions.prospect_outreach_authorized`). Enabling broadcasts later never retroactively sends an edition authorized in test-only mode.
- **Dispatch (`broadcast::tick` -> `resend::send_for_workspace`)**:
  - Rechecks master `COMET_RESEND_DELIVERY=enabled`, tenant `enabled`, verified `workspace_sender_domains`, resolved workspace `api_key_ref`, `webhook_secret_ref`, `COMET_PUBLIC_URL`, and recipient eligibility before claiming each delivery.
  - Marks non-test recipients `blocked` when broadcasts are not enabled at both authorization and dispatch.
  - Sends each email with the workspace's own resolved Bearer API key, verified/authorized `from`, `Idempotency-Key: comet-delivery/<delivery_id>`, and tags `[{"name": "comet_delivery_id", "value": "<delivery_id>"}, {"name": "comet_workspace_id", "value": "<workspace_id>"}]`.
  - Isolates `Throttled` and `Paused` responses per workspace within a worker tick so one tenant's quota or key issue never starves other tenants.

## Webhook Attribution, Colliding Events & Unsubscribe

### Endpoints

- `POST /webhooks/resend/{workspace_id}` — Recommended for per-tenant Resend accounts or per-workspace webhook endpoints. Pins attribution to `{workspace_id}`, verifies Svix headers strictly against that workspace's `webhook_secret_ref` before JSON parsing (`401` on mismatch), returns `503` if the workspace is unknown, disabled/unconfigured for webhooks, or unverified when `require_verified_domain: true`, and ignores mismatched senders (`200`).
- `POST /webhooks/resend` — Shared webhook endpoint supporting legacy single-workspace setups and multi-tenant Resend accounts. Verifies Svix headers across configured secrets in constant time before JSON parsing (`401` if none match), then attributes strictly to the unique signature-verified workspace whose authorized/verified sender matches `data.from`. Unrelated team senders, transactional auth mail (`COMET_RESEND_FROM`), unverified workspaces, or ambiguous matches are acknowledged with `200 {"ok": true, "outcome": "ignored"}` and zero database writes.
- `GET` / `POST /unsubscribe/{token}` — Privacy-preserving RFC 8058 one-click unsubscribe across all configured workspaces (legacy and `COMET_RESEND_TENANTS`). Unconfigured servers return `503`. Tokens belonging to unknown/unconfigured workspaces return the identical private `200` confirmation page with zero mutations.

### Cross-Tenant Collision Isolation

- **Deduplication**: `ses_events.dedup_key` is scoped per workspace (`svix:<workspace_id>:<svix_id>:<recipient>`), and `semantic_key` includes `<workspace_id>`. Identical `svix-id` values arriving for two tenants never suppress or duplicate-drop each other.
- **Provider message ID correlation**: Delivery correlation (`broadcast_deliveries`) scopes both `provider_message_id` lookups and backfill conflict checks to `workspace_id` (indexed by `broadcast_deliveries_workspace_provider_msg` in migration `0035`). Colliding `email_id` values across separate Resend accounts never conflict or leak across tenants.
- **Cross-tenant tag/delivery mismatch**: Events carrying a `comet_workspace_id` or `comet_delivery_id` belonging to another workspace are ignored without mutating the other tenant.
- **Suppression isolation**: `ses_suppressions` is keyed by `(workspace_id, email)`, and hard-bounce / complaint / provider-suppression hygiene updates only `contacts`, `subscriptions`, `actions`, and `outreach_plans` within the attributed `workspace_id`. Suppressing `shared@reader.example.invalid` in Tenant A never suppresses or excludes that address in Tenant B.

## Readiness & Kill Switches

- `outreach_status` (MCP / API) reports server-side routing readiness (`resend_ready`, `newsletter_broadcasts_enabled`) for the caller's workspace without exposing secrets or recipients.
- `outreach::snapshot` (owner console) and `newsletter_report.runtime` additionally evaluate live `workspace_sender_domains` verification status under tenant RLS.
- `/health` reports `"newsletters": true` and starts the newsletter worker when at least one configured workspace is ready.
- **Global kill switches**:
  - Unset `COMET_NEWSLETTER_BROADCASTS` and restart to immediately halt non-test broadcasts across all tenants while keeping per-tenant `test_recipient` sends available.
  - Unset `COMET_RESEND_DELIVERY` and restart to halt all Resend authorization and dispatch (also disables transactional login mail; owner API tokens keep working).
- **Per-tenant pause**: Set `"enabled": false` (or `"broadcasts_enabled": false`) on a single workspace entry in `COMET_RESEND_TENANTS` and restart. Leave `webhook_secret_ref` in place so bounces, complaints, and unsubscribes for prior sends keep reconciling.

## Example Configurations (Fictional Fixtures)

### Separate Resend Accounts per Tenant (Recommended)

```bash
# Transactional auth mail (kept strictly separate from tenants)
COMET_RESEND_DELIVERY=enabled
COMET_RESEND_API_KEY=re_fictional_platform_auth_key
COMET_RESEND_FROM=login@platform.example.invalid
COMET_PUBLIC_URL=https://harksome.example.invalid
COMET_NEWSLETTER_BROADCASTS=enabled

# Per-tenant server-only secrets (never placed inside JSON, DB, browser, or MCP)
COMET_RESEND_KEY_ALPHA=re_fictional_alpha_send_key
COMET_RESEND_WEBHOOK_ALPHA=whsec_fictional_alpha_high_entropy_secret
COMET_RESEND_DOMAINS_ALPHA=re_fictional_alpha_domains_key

COMET_RESEND_KEY_BETA=re_fictional_beta_send_key
COMET_RESEND_WEBHOOK_BETA=whsec_fictional_beta_high_entropy_secret
COMET_RESEND_DOMAINS_BETA=re_fictional_beta_domains_key

# Server-only tenant routing map
COMET_RESEND_TENANTS='{
  "11111111-1111-4111-8111-111111111111": {
    "enabled": true,
    "api_key_ref": "env:COMET_RESEND_KEY_ALPHA",
    "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_ALPHA",
    "domains_key_ref": "env:COMET_RESEND_DOMAINS_ALPHA",
    "domain": "mail.alpha.example.invalid",
    "require_verified_domain": true,
    "broadcasts_enabled": true
  },
  "22222222-2222-4222-8222-222222222222": {
    "enabled": true,
    "api_key_ref": "env:COMET_RESEND_KEY_BETA",
    "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_BETA",
    "domains_key_ref": "env:COMET_RESEND_DOMAINS_BETA",
    "domain": "mail.beta.example.invalid",
    "require_verified_domain": true,
    "broadcasts_enabled": false,
    "test_recipient": "owner@beta.example.invalid"
  }
}'
```

Register `POST /webhooks/resend/11111111-1111-4111-8111-111111111111` in Tenant Alpha's Resend account and `POST /webhooks/resend/22222222-2222-4222-8222-222222222222` in Tenant Beta's Resend account.

### Shared Resend Account with Domain-Scoped Sending Keys

```bash
COMET_RESEND_DELIVERY=enabled
COMET_RESEND_API_KEY=re_fictional_platform_auth_key
COMET_RESEND_FROM=login@platform.example.invalid
COMET_RESEND_DOMAINS_KEY=re_fictional_shared_domains_key
COMET_PUBLIC_URL=https://harksome.example.invalid

COMET_RESEND_KEY_ALPHA=re_fictional_alpha_domain_scoped_key
COMET_RESEND_KEY_BETA=re_fictional_beta_domain_scoped_key
COMET_RESEND_WEBHOOK_SHARED=whsec_fictional_shared_account_webhook_secret

COMET_RESEND_TENANTS='{
  "11111111-1111-4111-8111-111111111111": {
    "enabled": true,
    "api_key_ref": "env:COMET_RESEND_KEY_ALPHA",
    "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_SHARED",
    "domain": "mail.alpha.example.invalid",
    "require_verified_domain": true,
    "test_recipient": "owner@alpha.example.invalid"
  },
  "22222222-2222-4222-8222-222222222222": {
    "enabled": true,
    "api_key_ref": "env:COMET_RESEND_KEY_BETA",
    "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_SHARED",
    "domain": "mail.beta.example.invalid",
    "require_verified_domain": true,
    "test_recipient": "owner@beta.example.invalid"
  }
}'
```

Register `POST /webhooks/resend` once on the shared Resend account; Harksome verifies the Svix signature and attributes each event strictly by the verified sending domain while ignoring transactional platform mail.
