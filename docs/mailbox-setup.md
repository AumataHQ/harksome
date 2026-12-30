# Self-Service Tenant Mailbox Setup (Unipile V2)

Harksome supports two mutually isolated Unipile V2 mailbox onboarding modes so new SaaS tenants can connect their own email mailboxes without an operator configuring per-customer environment aliases, while preserving existing dedicated-alias and `unipile_account_import` enterprise setups untouched.

| Mode | `sender_accounts.credential_ref` | Provisioning | Channels | Connect / Reconnect / Disconnect |
| --- | --- | --- | --- | --- |
| **Opt-in Self-Service** (Release 3) | `env:UNIPILE_SELF_SERVICE` | Zero per-tenant env aliases. Uses one dedicated self-service V2 scope + scoped Account API Key (`COMET_UNIPILE_SELF_SERVICE_*`). | `email` only (`google`, `outlook`, `imap`) | Hosted Auth (`POST /v2/auth/link`) + HMAC-signed `account.add` / `account.reconnect` webhook + `GET /v2/accounts/{id}` verify + scope-verified `DELETE /v2/accounts/{id}` (or local-only disconnect). `unipile_account_import` is **refused**. |
| **Dedicated Workspace Alias** (existing) | `env:UNIPILE_<ALIAS>` listed in `COMET_UNIPILE_WORKSPACE_ALLOWLIST` | Operator maps exact workspace UUID to dedicated `<ALIAS>_API_KEY` and `<ALIAS>_ACCOUNT_SCOPE_ID`. | `email`, `linkedin` | Existing V2 `unipile_account_import` + local-only disconnect (`revoke_remote: false`) preserved without change. |

> **Delivery stays OFF by default.** Enabling `COMET_UNIPILE_SELF_SERVICE_MAILBOXES=enabled` activates mailbox onboarding, verification, reconnect, and disconnect only. It never enables `COMET_UNIPILE_LIVE_DELIVERY`, never grants `COMET_UNIPILE_TEST_ROUTES` / `COMET_PROSPECT_SENDERS`, and never changes payment or plan-approval gates. New senders remain `enabled: false` (`live_authorized: false`) until separately authorized for delivery.

---

## 1. Security Model & Tenant Isolation

1. **Zero broadened shared-credential access**
   - `env:UNIPILE_SELF_SERVICE` is rejected inside `COMET_UNIPILE_WORKSPACE_ALLOWLIST`.
   - At startup (`AccountCallbacksConfig::from_env` / `SelfServiceUnipileConfig::from_env`), Harksome fails closed if `COMET_UNIPILE_SELF_SERVICE_API_KEY` equals any `<ALIAS>_API_KEY` or `COMET_UNIPILE_SELF_SERVICE_ACCOUNT_SCOPE_ID` equals any `<ALIAS>_ACCOUNT_SCOPE_ID` referenced by `COMET_UNIPILE_WORKSPACE_ALLOWLIST`.
   - Self-service senders can never call `unipile_account_import` (`GET /v2/accounts` list is blocked for `env:UNIPILE_SELF_SERVICE`), preventing cross-tenant account discovery.
   - Enterprise `env:UNIPILE_<ALIAS>` senders never fall back to self-service credentials, and self-service senders never fall back to allowlisted aliases.
2. **Signed-callback-only binding (unsigned browser GET cannot bind)**
   - Because self-service tenants share one dedicated Unipile `account_scope_id`, an unsigned browser redirect (`GET /webhooks/unipile/hosted-auth?account_id=...&state=...`) has no cryptographic proof linking `account_id` to `state`.
   - For self-service sessions, `GET /webhooks/unipile/hosted-auth` **never calls Unipile and never binds an account**. While the session is pending it returns `202 Accepted` (`{"ok": true, "outcome": "pending_callback"}`, or HTML `"Finishing Connection"`). Once Unipile delivers the HMAC-signed `POST /webhooks/unipile/hosted-auth` (`account.add` / `account.reconnect`), a subsequent `GET` with the matching `account_id` returns `200 OK` (`{"ok": true, "outcome": "duplicate"}`), while a mismatched `account_id`, expired session, or cancelled session returns `401 Unauthorized`.
   - `POST /webhooks/unipile/hosted-auth` enforces route-level `unipile-signature` HMAC-SHA256 verification (`COMET_UNIPILE_HOSTED_AUTH_SECRET`, replay skew window), rejects per-alias signature mode for self-service senders, verifies single-use SHA-256 `state_hash`, reconciles `account_scope_id`, calls `GET /v2/accounts/{account_id}` to confirm scope match + channel compatibility + authoritative `account.user_id` mailbox match against `sender_accounts.address` (never trusting display `name`), and enforces PostgreSQL global `UNIQUE(provider_account_id)` + per-workspace RLS.
3. **Scope-verified sync, reconnect, disconnect, inbound, and outbound**
   - `unipile_account_sync` preserves `self_service` provenance, inspects evaluated Google/Microsoft OAuth send scopes (`oauth_send_scope_missing` blocker when send permission is absent), and fails closed on `403 api/scope_mismatch` (transitioning status out of `ok` with `last_error_code = "account_scope_mismatch"`, invalidating approved plans, and blocking passive promotion).
   - `unipile_account_disconnect` defaults to `revoke_remote: true` for self-service senders (still supporting `revoke_remote: false` for local-only disconnect), refuses remote deletion of any account lacking `capabilities.self_service == true` or marked `imported: true`, and pre-verifies `GET /v2/accounts/{id}` scope ownership before issuing `DELETE /v2/accounts/{id}`.
   - Inbound webhooks (`POST /webhooks/unipile`) and account-status webhooks (`POST /webhooks/unipile/account-status`) reconcile `account_scope_id` against `unipile_accounts.capabilities.account_scope_id` (ignoring mismatched scopes with zero workspace mutations), bind purely via server-side `unipile_accounts.provider_account_id` (never payload workspace fields), and retain V2's per-tenant correspondent privacy filter (`permitted_correspondent` checks `unipile_deliveries` scoped to `(workspace_id, sender_id, provider_account_id)`).
   - Outbound dispatch (`UnipileDispatchProvider` + `UnipileOutboundAdapter`) enforces `LiveGate`, `sender_accounts.enabled && live_authorized`, `channel == "email"`, matching self-service `account_scope_id`, non-imported provenance, verified mailbox identity, and evaluated OAuth send permissions.

---

## 2. Server Configuration

All self-service settings default to **OFF** and fail closed if partially configured.

### Required Environment Variables

| Variable | Required Value / Format | Purpose |
| --- | --- | --- |
| `COMET_UNIPILE_V2` | `1` | Enables Unipile API v2 (`https://api.unipile.com`). |
| `COMET_UNIPILE_SELF_SERVICE_MAILBOXES` | `enabled` | Exact opt-in switch (`""`/`0`/`false`/`disabled` = off; any other value fails closed). **Does not enable outbound delivery.** |
| `COMET_UNIPILE_SELF_SERVICE_API_KEY` | Dedicated scoped V2 Account API Key | Scoped exclusively to `COMET_UNIPILE_SELF_SERVICE_ACCOUNT_SCOPE_ID`. Must NOT match any `<ALIAS>_API_KEY` in `COMET_UNIPILE_WORKSPACE_ALLOWLIST`. |
| `COMET_UNIPILE_SELF_SERVICE_ACCOUNT_SCOPE_ID` | `scope_[A-Za-z0-9_-]{1,122}` | Dedicated Unipile V2 Account Scope for self-service customer mailboxes. Must NOT match any `<ALIAS>_ACCOUNT_SCOPE_ID` in `COMET_UNIPILE_WORKSPACE_ALLOWLIST`. |
| `COMET_UNIPILE_HOSTED_AUTH_ENABLED` | `1` | Enables `/webhooks/unipile/hosted-auth`. |
| `COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL` | `https://<public-host>/webhooks/unipile/hosted-auth` | Validated public HTTPS callback URL (also used as fallback `redirect_uri` when `COMET_UNIPILE_HOSTED_AUTH_REDIRECT_URI` / `COMET_UNIPILE_HOSTED_AUTH_SUCCESS_REDIRECT_URL` are unset). |
| `COMET_UNIPILE_HOSTED_AUTH_SECRET` | Random secret (`>= 16` bytes, distinct) | HMAC-SHA256 signing secret for the Unipile V2 Hosted Auth webhook endpoint (`account.add`, `account.reconnect`). Must NOT be combined with `COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1`. |

### Strongly Recommended Companion Webhook Endpoints (Distinct Secrets)

| Variable | Required Value / Format | Purpose |
| --- | --- | --- |
| `COMET_UNIPILE_ACCOUNT_STATUS_ENABLED` | `1` | Enables `POST /webhooks/unipile/account-status` for live disconnect/lock/reconnect updates. |
| `COMET_UNIPILE_ACCOUNT_STATUS_SECRET` | Distinct secret (`>= 16` bytes) | HMAC secret for V2 account lifecycle events (`account.status.*`, `account.locked`, `account.unlocked`, `account.remove`). |
| `COMET_UNIPILE_WEBHOOK_ENABLED` | `1` | Enables `POST /webhooks/unipile` for inbound replies, opt-outs, and bounces. |
| `COMET_UNIPILE_WEBHOOK_SECRET` | Distinct secret (`>= 16` bytes) | HMAC secret for V2 inbound email events (`email.new`, `email.new.bounce`). |

### Optional Redirect & Local Testing Variables

| Variable | Default / Purpose |
| --- | --- |
| `COMET_UNIPILE_HOSTED_AUTH_REDIRECT_URI` (or `COMET_UNIPILE_HOSTED_AUTH_SUCCESS_REDIRECT_URL`) | Optional dedicated public HTTPS browser return URL sent as V2 `redirect_uri` on `POST /v2/auth/link`. Defaults to `COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL` when unset. Caller-supplied URLs are always rejected. |
| `COMET_UNIPILE_HOSTED_AUTH_FAILURE_REDIRECT_URL` | Optional public HTTPS failure redirect URL. |
| `COMET_UNIPILE_SELF_SERVICE_DSN` | Production pins to `https://api.unipile.com` (omit in production). Loopback tests (`COMET_UNIPILE_ALLOW_LOOPBACK=1`) require an explicit `http://127.0.0.1:<port>` URL. |
| `COMET_UNIPILE_LIVE_DELIVERY` | **Keep unset (`disabled`)** during onboarding rollout. Separately controlled live delivery gate. |

### Unipile V2 Dashboard Setup (One-Time Operator Prerequisite)

1. Create a dedicated Unipile V2 **Account Scope** (e.g. `scope_harksome_self_service`) separate from any internal/enterprise workspace scopes.
2. Create a scoped **Account API Key** restricted strictly to that scope (least privilege; do not use an org-wide unscoped key).
3. Register three scope-filtered **V2 Webhook Endpoints** in Unipile with three distinct signing secrets:
   - `https://<host>/webhooks/unipile/hosted-auth` — events: `account.add`, `account.reconnect` (`COMET_UNIPILE_HOSTED_AUTH_SECRET`).
   - `https://<host>/webhooks/unipile/account-status` — events: `account.status.running`, `account.status.connecting`, `account.status.disconnected`, `account.status.partial`, `account.status.errored`, `account.status.degraded`, `account.locked`, `account.unlocked`, `account.remove` (`COMET_UNIPILE_ACCOUNT_STATUS_SECRET`).
   - `https://<host>/webhooks/unipile` — events: `email.new`, `email.new.bounce` (`COMET_UNIPILE_WEBHOOK_SECRET`).

---

## 3. Owner Console Commands & UI Integration Contract

All mailbox setup commands run through the existing authenticated owner console endpoint (`POST /api/command`, human owner/admin session + CSRF header). Mutating commands require a unique `Idempotency-Key` header (1–128 chars). No new command names or migrations are required.

### Step 0: Check Server Self-Service Capability & Existing Senders

**Command:** `unipile_account_list` (read-only, no `Idempotency-Key` needed)

```json
{
  "name": "unipile_account_list",
  "arguments": { "channel": "email", "limit": 25 }
}
```

**Response shape (relevant fields):**

```json
{
  "after_id": "<uuid-or-null>",
  "external_delivery": false,
  "self_service": {
    "enabled": true,
    "configured": true,
    "hosted_auth_ready": true,
    "credential_ref": "env:UNIPILE_SELF_SERVICE",
    "channels": ["email"],
    "providers": ["google", "outlook", "imap"],
    "callback_mode": "signed_webhook_required"
  },
  "accounts": [
    {
      "sender_id": "<uuid>",
      "name": "Alice Desk",
      "channel": "email",
      "address": "alice@tenant-a.example",
      "credential_ref": "env:UNIPILE_SELF_SERVICE",
      "self_service": true,
      "enabled": false,
      "version": 1,
      "account": {
        "id": "<uuid>",
        "provider_account_id": "acc_...",
        "provider_type": "GOOGLE",
        "status": "ok",
        "provider_status": "OK",
        "capabilities": {
          "self_service": true,
          "account_scope_id": "scope_...",
          "verified_identity": "alice@tenant-a.example",
          "oauth_capabilities": {
            "evaluated": true,
            "can_send_email": true,
            "can_read_email": true,
            "missing_send_scopes": []
          }
        },
        "last_error_code": null,
        "connected_at": "2026-01-01T00:00:00Z",
        "reconnected_at": null,
        "last_synced_at": "2026-01-01T00:00:00Z",
        "disconnected_at": null
      },
      "readiness": {
        "connection_status": "connected",
        "account_ready": true,
        "ready_for_delivery": false,
        "credentials_configured": true,
        "blockers": ["live_providers_disabled"]
      }
    }
  ]
}
```

**UI gating rule:** Show the self-service "Connect email mailbox" flow only when `self_service.enabled && self_service.configured && self_service.hosted_auth_ready`. For senders where `self_service === false`, keep the existing dedicated-alias `unipile_account_import` / local-disconnect UI.

### Step 1: Create Disabled Self-Service Email Sender

**Command:** `sender_save` (requires `Idempotency-Key`)

```json
{
  "name": "sender_save",
  "arguments": {
    "name": "Alice Desk",
    "channel": "email",
    "address": "alice@tenant-a.example",
    "provider": "unipile",
    "credential_ref": "env:UNIPILE_SELF_SERVICE",
    "enabled": false
  }
}
```

- Always save with `"enabled": false` and `"channel": "email"`.
- The `"address"` MUST match the exact mailbox the tenant will authenticate in Unipile Hosted Auth (verified against V2 `account.user_id`).
- Returns `{ "id": "<sender_id>", "version": 1, ... }`.

### Step 2: Start Hosted Auth Onboarding

**Command:** `unipile_connect_start` (requires `Idempotency-Key`)

```json
{
  "name": "unipile_connect_start",
  "arguments": {
    "sender_id": "<sender_id>",
    "providers": ["google", "outlook", "imap"],
    "ttl_minutes": 15
  }
}
```

- `providers` is optional (defaults to `["google", "outlook", "imap"]`; valid subset values: `"google"`, `"outlook"`, `"imap"`).
- `ttl_minutes` is optional (clamped `5..=60`, default `15`).
- Do **not** send `redirect_uri`, `notify_url`, `success_redirect_url`, or `failure_redirect_url` (rejected fail-closed).
- **Response:**

```json
{
  "session_id": "<uuid>",
  "sender_id": "<sender_id>",
  "flow_type": "create",
  "url": "https://account.unipile.com/...",
  "expires_at": "2026-01-01T00:15:00Z"
}
```

- Open `url` in a popup or top-level redirect. The one-time URL is not persisted in the `commands` ledger.

### Step 3: Wait for Signed Callback & Poll Status

When the user finishes Hosted Auth in Unipile:
1. Unipile redirects the user's browser to `redirect_uri` (`/webhooks/unipile/hosted-auth`). If the signed webhook has not arrived yet, Harksome returns `202 Accepted` (`"Finishing Connection"`).
2. Unipile delivers the HMAC-signed `POST /webhooks/unipile/hosted-auth` (`account.add`). Harksome verifies the signature, scope, and `GET /v2/accounts/{id}` mailbox identity, then binds `unipile_accounts`.
3. The UI polls **`unipile_account_get`** (read-only, no `Idempotency-Key`):

```json
{
  "name": "unipile_account_get",
  "arguments": { "sender_id": "<sender_id>" }
}
```

- Watch `readiness.connection_status`:
  - `"not_connected"` -> still waiting on user or signed callback.
  - `"connected"` + `readiness.account_ready === true` -> mailbox verified! (Note: `readiness.ready_for_delivery` remains `false` with blocker `"live_providers_disabled"` until live delivery is separately enabled.)
  - `"connected"` + `"oauth_send_scope_missing"` in `readiness.blockers` -> user granted incomplete Google/Microsoft scopes; prompt them to reconnect and grant send permissions.
  - `"reconnect_required"` -> prompt **Step 5 (Reconnect)**.
  - `"disconnected"` -> mailbox was disconnected.

*(Fallback / manual proof completion)*: `unipile_connect_complete` accepts `{ "sender_id", "notify_body", "unipile_signature", "provider_account_id"? }` (requires `Idempotency-Key`) only with an authentic HMAC-signed Unipile webhook body; unsigned `provider_account_id` claims are always rejected.

### Step 4: Verify / Refresh Connection

**Command:** `unipile_account_sync` (requires `Idempotency-Key`)

```json
{
  "name": "unipile_account_sync",
  "arguments": { "sender_id": "<sender_id>" }
}
```

- Performs a live `GET /v2/accounts/{id}` verification against the self-service scope, refreshes `status`, `provider_status`, `capabilities.oauth_capabilities`, and `capabilities.initial_sync`, and fails closed if mailbox identity, channel, or `account_scope_id` changed.

### Step 5: Reconnect Expired or Degraded Mailbox

**Command:** `unipile_reconnect_start` (requires `Idempotency-Key`)

```json
{
  "name": "unipile_reconnect_start",
  "arguments": {
    "sender_id": "<sender_id>",
    "ttl_minutes": 15
  }
}
```

- Calls `POST /v2/auth/link` with `account_id` (and no `providers`), targeting the exact existing bound account.
- Opens the returned `url` and polls `unipile_account_get` until the signed `account.reconnect` webhook completes and `status` returns to `"ok"`.
- Refuses accounts marked `status == "deleted"` (start a fresh `unipile_connect_start` instead) or `capabilities.imported == true`.

### Step 6: Disconnect Mailbox

**Command:** `unipile_account_disconnect` (requires `Idempotency-Key`)

```json
{
  "name": "unipile_account_disconnect",
  "arguments": {
    "sender_id": "<sender_id>",
    "revoke_remote": true
  }
}
```

- `revoke_remote` defaults to **`true`** for self-service senders (`env:UNIPILE_SELF_SERVICE`): Harksome pre-verifies `GET /v2/accounts/{id}` matches the configured self-service `account_scope_id`, calls `DELETE /v2/accounts/{id}`, marks the local binding `deleted`, cancels pending connect/reconnect sessions, and invalidates approved outreach plans. After remote deletion, the owner can call `unipile_connect_start` to connect a new mailbox.
- Pass `"revoke_remote": false` for a local-only disconnect (preserves the remote Unipile account so the owner can later run `unipile_reconnect_start` without recreating the account).
- Existing allowlisted (`env:UNIPILE_<ALIAS>`) V2 senders continue to default to `revoke_remote: false` and refuse `revoke_remote: true`.

### Key Blocker Codes Surfaced to UI (`readiness.blockers`)

| Blocker Code | Meaning / UI Action |
| --- | --- |
| `self_service_mailbox_disabled` | Server does not have `COMET_UNIPILE_V2=1` + `COMET_UNIPILE_SELF_SERVICE_MAILBOXES=enabled` + valid key/scope. Hide or disable self-service connect CTA. |
| `self_service_email_only` | Self-service sender was created with a non-email channel. Prompt owner to use an `email` sender or enterprise workspace allowlist. |
| `account_not_connected` | Sender saved, Hosted Auth not completed yet. Show "Connect mailbox". |
| `account_credentials_required` / `account_stopped` / `account_restricted` | Provider session expired, locked, or errored. Show "Reconnect mailbox". |
| `oauth_send_scope_missing` | Google/Microsoft OAuth grant is missing send permissions (`gmail.modify`/`gmail.send` or `Mail.ReadWrite`+`Mail.Send`). Prompt reconnect with full email permissions. |
| `sender_identity_mismatch` / `sender_identity_unverified` | Remote mailbox `user_id` did not match `sender_accounts.address`. Prompt owner to verify sender address or reconnect the right mailbox. |
| `live_providers_disabled` | Expected when live outbound delivery is off by default. Mailbox connection itself is ready (`account_ready: true`). |

---

## 4. Unipile V2 Provider Capability Limits & External Dependencies

1. **No programmatic per-tenant `account_scope_id` or API-key provisioning API in Unipile V2**
   - Unipile V2's verified OpenAPI surface exposes account and Hosted Auth endpoints (`POST /v2/auth/link`, `GET/DELETE /v2/accounts/{id}`) scoped by a pre-created `account_scope_id`, but does **not** expose an API to create a new Account Scope or issue a new per-scope Account API Key on tenant signup.
   - **What Harksome enforces today:** Self-service tenants share one dedicated operator-provisioned self-service scope (`COMET_UNIPILE_SELF_SERVICE_ACCOUNT_SCOPE_ID`) + scoped API key strictly disjoint from `COMET_UNIPILE_WORKSPACE_ALLOWLIST`; Harksome enforces tenant ownership in PostgreSQL (RLS, global `UNIQUE(provider_account_id)`, single-use hashed state tokens, signed-webhook-only binding, refusing `GET /v2/accounts` list/import, and per-tenant inbound correspondent filtering).
   - **External dependency for provider-level per-tenant key isolation:** Unipile V2 adding programmatic Scope + Scoped API Key provisioning APIs (until then, tenants requiring hard provider-key isolation must be provisioned via `COMET_UNIPILE_WORKSPACE_ALLOWLIST`).
2. **Scope-level webhook registration & static HMAC signing secret**
   - Unipile V2 `POST /v2/auth/link` accepts `redirect_uri` + `state` + `account_scope_id` but does **not** accept a per-link `notify_url`.
   - **External dependency:** The operator must configure Unipile V2 Webhook Endpoints subscribed to the self-service scope for `/webhooks/unipile/hosted-auth`, `/webhooks/unipile/account-status`, and `/webhooks/unipile` with distinct HMAC secrets. Self-service onboarding cannot operate without signed `account.add` / `account.reconnect` webhook delivery.
3. **Google & Microsoft OAuth App Verification and Required Scopes**
   - Google Gmail OAuth requires verified app consent for `gmail.modify` (or `gmail.send` + `gmail.readonly`), and Microsoft Outlook OAuth requires `User.Read` + `Mail.ReadWrite` + `Mail.Send`.
   - Harksome evaluates returned `oauth_scope` during connect and sync and blocks delivery (`oauth_send_scope_missing`) if send permissions are missing.
4. **Email-Only Self-Service Least Privilege**
   - LinkedIn self-service onboarding is intentionally excluded (`self_service_email_only`). LinkedIn requires explicit workspace allowlist provisioning, `COMET_LINKEDIN_AUTHORIZED=enabled`, human approval checks, and optional `COMET_LINKEDIN_INMAIL=enabled`.
5. **Separate Live Outbound Delivery Activation**
   - Connecting a self-service mailbox does not authorize outbound sending. Outbound delivery remains governed by `COMET_UNIPILE_LIVE_DELIVERY=enabled`, `COMET_UNIPILE_TEST_ROUTES` or `COMET_PROSPECT_SENDERS`, owner `sender_save(enabled: true)`, and human plan approval.
