> This document describes the V1 simulation release. For the current restricted deployment, see [Unipile V2 setup and rollback](unipile-v2.md).

# Unipile Integration Contract (integration)

Harksome keeps **real outreach disabled by default**. `sender_accounts.live_providers_disabled` remains enforced at the PostgreSQL layer, `external_delivery` remains `false`, and the Unipile outbound adapter is **not wired to a live delivery worker** in this release.

This document records the verified Unipile v1 API contract, explicit channel and newsletter limitations, server-only credential configuration, account lifecycle, outbound error/reconciliation semantics, and the integration contracts for **delivery worker** (delivery worker) and **integration** (reply ingestion).

---

## Verified Unipile v1 API Surface & Channel Limits

Verified against official Unipile developer documentation (`developer.unipile.com`):

| Capability | Unipile v1 Endpoint | Status in integration |
|---|---|---|
| Hosted Auth create / reconnect | `POST /api/v1/hosted/accounts/link` | Supported (owner-only; `create` passes `providers`, `reconnect` passes `reconnect_account` and omits `providers`) |
| Account inspection / sync | `GET /api/v1/accounts/{id}`, `GET /api/v1/accounts` | Supported |
| Account disconnect / revoke | `DELETE /api/v1/accounts/{id}?provider_session_revoke=true\|false` | Supported |
| 1:1 authorized email | `POST /api/v1/emails` (`multipart/form-data`, `custom_headers`) | Supported in typed adapter |
| Small-batch email newsletter recipient | `POST /api/v1/emails` (one message per consented subscriber, capped at 50/batch) | Supported with explicit batch cap; **not bulk ESP** |
| Email reconciliation lookup | `GET /api/v1/emails?account_id=...&folder=SENT&include_headers=true` | Supported (`X-Comet-Correlation-Id`) |
| LinkedIn profile resolution | `GET /api/v1/users/{identifier}?account_id=...` | Supported (Classic public slugs -> `provider_id`) |
| LinkedIn 1:1 message (new / existing chat) | `POST /api/v1/chats`, `POST /api/v1/chats/{chat_id}/messages` | Supported in typed adapter |
| LinkedIn InMail | `POST /api/v1/chats` (`linkedin[inmail]=true`, `subject`) | Conditional — only when synced account reports Premium, Sales Navigator, or Recruiter capability |
| LinkedIn reconciliation lookup | `GET /api/v1/chats`, `GET /api/v1/chats/{chat_id}/messages` | Supported (outbound `is_sender` + `body_sha256` + timestamp window) |
| Native LinkedIn Newsletters / Articles | None | **Explicitly unsupported** |
| Bulk email newsletter broadcasting | None (mailbox API, not bulk ESP) | **Explicitly unsupported** |
| WhatsApp / SMS outbound | Out of scope for integration | **Explicitly unsupported** |

### Explicit Limitations & Channel Caps

1. **Email (Gmail, Google Workspace, Outlook, IMAP)**
   - **Recommended daily volume** (per Unipile guidance):
     - Standard Gmail: **50–100/day** (new/warming mailboxes **20–50/day**; approximate ceiling ~150/day).
     - Google Workspace: **100–150/day** (scalable toward ~300/day only with strong domain reputation and healthy reply/bounce rates).
     - Concurrency: Gmail and Outlook throttle concurrent API bursts; pace sends across working hours.
   - **Newsletter limitations (explicit)**:
     - `bulk_newsletter_broadcast`: **Unsupported**. Unipile operates connected personal/workspace mailboxes, not dedicated bulk ESP infrastructure. `UnipileOutboundAdapter` enforces `MAX_UNIPILE_EMAIL_NEWSLETTER_BATCH = 50` per edition batch and refuses larger batches with `DeliveryOutcome::UnsupportedCapability`.
     - `newsletter_list_and_unsubscribe_management`: **Unsupported**. Unipile does not provide mailing-list management, double opt-in verification, RFC 8058 one-click unsubscribe endpoints, or dedicated domain warming.

2. **LinkedIn**
   - **Rate limits & pacing** (per Unipile guidance):
     - Unipile's pre-emptive rate limiter defaults to **~10 requests/minute** and recommends **<= ~100 actions/day** per account across messaging, lookups, and posts, returning HTTP `429` (`errors/too_many_requests`) with `Retry-After` and `x-ratelimit-*` headers before hitting LinkedIn.
     - Calls should be spread with randomized working-hour pacing, never rigid robotic bursts.
     - Session fragility: password changes, 2FA, or LinkedIn checkpoints move the account to `CREDENTIALS` or `errors/account_restricted` and require owner reconnection.
   - **Newsletter & messaging limitations (explicit)**:
     - `linkedin_newsletter_publish`: **Unsupported**. Unipile has **no API endpoint** for creating, managing, or publishing native LinkedIn Newsletters or long-form LinkedIn Articles; native LinkedIn Newsletters are restricted to LinkedIn's web Creator/Page UI. (Unipile's `@newsletter` identifiers belong to WhatsApp Channels, not LinkedIn.)
     - `linkedin_inmail`: **Unsupported** unless the synced LinkedIn account explicitly reports `premium`, `sales_navigator`, or `recruiter` capabilities (and still requires available LinkedIn InMail credits).
     - `linkedin_bulk_message` / `linkedin_cold_message_without_connection`: **Unsupported** for non-connections without InMail capability/credits.

3. **WhatsApp & SMS**
   - `whatsapp_outbound_delivery` and `sms_outbound_delivery`: **Explicitly unsupported** in integration.

---

## Safe Server-Only Configuration (Per-Workspace Allowlist)

Configure Hosted Auth notification and redirect URLs on the server as described in [account callbacks](account-callbacks.md). Owner commands reject per-request overrides.

Secrets are never accepted over `/api/command` or `/mcp`, never stored in PostgreSQL, and redacted in `Debug` output (`[REDACTED]`).

Unipile credential resolution is **fail-closed** and strictly controlled by an explicit server-configured per-workspace allowlist:

1. **Dedicated Unipile alias namespace**: A Unipile sender's `sender_accounts.credential_ref` must match `^env:UNIPILE_[A-Z0-9][A-Z0-9_]{0,79}$` and must not end with `_API_KEY`, `_DSN`, `_WEBHOOK_SECRET`, or `_NOTIFY_URL`. Non-provider variable names (such as `env:DATABASE_URL` or `env:SENDER_KEY`) are rejected before any environment lookup or network call.
2. **Explicit per-workspace allowlist (`COMET_UNIPILE_WORKSPACE_ALLOWLIST`)**: The server operator defines a JSON object mapping exact workspace UUIDs to their authorized `env:UNIPILE_*` aliases. Wildcards, non-UUID keys, non-Unipile names, and aliases shared across multiple workspaces are all rejected fail-closed:

```sh
# Fictional example only — never commit real tokens or DSNs
export COMET_UNIPILE_WORKSPACE_ALLOWLIST='{
  "11111111-1111-1111-1111-111111111111": ["env:UNIPILE_FICTIONAL_A_MAIL", "env:UNIPILE_FICTIONAL_A_LI"],
  "22222222-2222-2222-2222-222222222222": ["env:UNIPILE_FICTIONAL_B"]
}'
```

3. **Dedicated suffixed variables only (no raw or global fallback)**: After `(workspace_id, credential_ref)` is authorized by `COMET_UNIPILE_WORKSPACE_ALLOWLIST`, Harksome reads ONLY the concrete suffixed variables for that exact alias (`<ALIAS>` = `UNIPILE_<SUFFIX>`):

| Setting | Dedicated env var | Fallback | Required |
|---|---|---|---|
| API key (`X-API-KEY`) | `<ALIAS>_API_KEY` | **None** (no raw `<ALIAS>` lookup) | Yes |
| DSN origin (`https://apiXX.unipile.com:PORT`) | `<ALIAS>_DSN` | **None** (no global `UNIPILE_DSN`) | Yes |
| Webhook signing secret | `<ALIAS>_WEBHOOK_SECRET` | **None** (no global secret) | Required for signed callbacks |
| Hosted Auth `notify_url` | `<ALIAS>_NOTIFY_URL` | **None** (no global URL) | Optional |

If `COMET_UNIPILE_WORKSPACE_ALLOWLIST` is unset, empty, or malformed—or if a sender references an alias not assigned to its workspace—Harksome fails closed before any environment read or network request.

### Transport & SSRF Guardrails

- **DSN Policy (`DsnPolicy::ProductionHttpsOnly`)**: Requires `https://`, forbids embedded userinfo, paths, queries, fragments, and loopback hosts, and requires an official `*.unipile.com` host.
- **Test-Only Policy (`DsnPolicy::LoopbackHttpOnly`)**: Strictly permits `http://127.0.0.1:<port>`, `http://[::1]:<port>`, or `http://localhost:<port>` so simulated provider tests can never contact real external hosts. For owner `/api/command` tests against a local mock server, set `COMET_UNIPILE_SIMULATED_LOOPBACK=1`.
- **Redirects disabled**: `reqwest` runs with `redirect::Policy::none()` so `X-API-KEY` can never be forwarded to a redirect target.
- **No HTTP inside DB transactions**: Every lifecycle and delivery operation uses short PostgreSQL transactions strictly separated from network I/O.

---

## Account Lifecycle & Minimal Bindings

### MCP Read Exposure (`sender_list`)

`sender_list` keeps its existing fields (`id`, `name`, `channel`, `address`, `provider`, `enabled`, `version`, `availability`, `live_senders: 0`, `external_delivery: false`) and adds per-sender readiness and explicit capability metadata:

- `connection_status`: `simulation_only | not_connected | connecting | connected | reconnect_required | disconnected`
- `account_ready`: boolean (whether a bound Unipile account is `ok` and not disconnected)
- `ready_for_delivery`: boolean (requires `account_ready`, `enabled = true`, `credentials_configured = true`, and supported channel — always `false` while `live_providers_disabled` holds)
- `credentials_configured`: boolean only (`true` only when `credential_ref` is a valid `env:UNIPILE_*` alias explicitly allowlisted for the sender's workspace in `COMET_UNIPILE_WORKSPACE_ALLOWLIST`; **never** leaks env var names, allowlist contents, or `provider_account_id` to agents)
- `blockers`: machine-readable list (e.g. `["live_providers_disabled", "credential_ref_not_allowlisted", "account_not_connected", "sender_identity_mismatch"]`)
- `supported_actions`, `unsupported_actions`, `limits`

### Owner-Only `/api/command` Bindings & Authoritative Binding Proof

All Unipile management commands require owner (`human = true`) authority and are absent from MCP `tools/list`:

- Read: `unipile_account_list`, `unipile_account_get`, `unipile_delivery_list`
- Write (require `Idempotency-Key` and server-allowlisted workspace credentials):
  - `unipile_connect_start` (`sender_id`, optional `providers`, `ttl_minutes`) -> generates a server-only single-use `state_token`, stores only `sha256(state_token)` in `unipile_connect_sessions`, sends `name: state_token` directly to Unipile (`POST /api/v1/hosted/accounts/link`, `type: "create"`), and returns the transient wizard `url` once (never returning `state_token` and never persisting `url` in `commands` or `events`).
  - `unipile_connect_complete` (`sender_id`, `notify_body`, `unipile_signature`, optional `provider_account_id`) -> **rejects arbitrary owner-supplied `provider_account_id` values** without authoritative proof. Verifies `unipile-signature` HMAC-SHA256 against the workspace alias's `<ALIAS>_WEBHOOK_SECRET` before parsing or calling Unipile, validates single-use/unexpired `state_hash` for `(workspace_id, sender_id)`, fetches authoritative state via `GET /api/v1/accounts/{id}`, enforces channel compatibility AND verified sender identity match (`connection_params.mail.username` / `mail.email` for email; `connection_params.im.publicIdentifier` / `im.id` for LinkedIn) against `sender_accounts.address`, rejects duplicate global `provider_account_id` claims, and binds/updates `unipile_accounts`.
  - `unipile_reconnect_start` (`sender_id`, optional `ttl_minutes`) -> calls Hosted Auth with `type: "reconnect"` and `reconnect_account` (omitting `providers`), validating the target account ID and verified sender identity on callback completion.
  - `unipile_account_sync` (`sender_id`) -> refreshes `status`, `provider_status`, `capabilities`, and `last_synced_at` via `GET /api/v1/accounts/{id}`, re-verifying remote account type and sender identity; fails closed on mismatch by moving the account to `credentials_required`, clearing stale verified identity, invalidating approved plans, and returning an error (and marks `deleted` + sets `disconnected_at` + invalidates approved plans on `404`).
  - `unipile_account_disconnect` (`sender_id`, optional `revoke_remote` default `true`, `revoke_provider_session` default `true`) -> optionally calls `DELETE /api/v1/accounts/{id}`, sets `disconnected_at = now()`, cancels open connect sessions, and invalidates approved plans referencing the sender.

---

## Integration Contract with delivery worker (Delivery Worker)

Migration `0006` remains reserved for delivery worker; Unipile uses additive migration `0007_unipile.sql` and does not alter `actions` columns (it ensures an idempotent `UNIQUE (workspace_id, id)` target on `actions` so `unipile_deliveries(workspace_id, action_id)` enforces tenant-safe foreign keys).

### Narrow Typed Adapter (`src/unipile.rs`)

delivery worker interacts with Unipile through `UnipileOutboundAdapter`:

1. **Pre-check readiness**: Call `adapter.inspect_readiness(workspace_id, sender_id)` alongside reading `plan_details` before claiming/dispatching a touch.
2. **Resolve server client**: Load `WorkspaceCredentialAllowlist::from_env()` and call `unipile::resolve_sender_client(&db, workspace_id, sender_id, &allowlist, policy)` (fails closed on unconfigured allowlists, non-Unipile aliases, or cross-workspace aliases before any env lookup or HTTP call).
3. **Construct a deterministic `OutboundRequest`**:
   - `correlation_id`: stable deterministic key scoped to the workspace (e.g. `comet:touch:<touch_id>` or `comet:action:<action_id>`), 1–128 printable non-whitespace bytes. Reusing the same `correlation_id` with a different sender, recipient, subject, or body returns `PermanentFailure { code: "correlation_id_payload_mismatch" }`.
   - `action_id`: optional `actions.id` once delivery worker creates the delivery action row.
   - `payload`: `OutboundPayload::Email`, `EmailNewsletterRecipient`, `LinkedinMessage`, `LinkedinInmail`, or `LinkedinNewsletterUnsupported`.
4. **Handle every `DeliveryOutcome` variant**:
   - `Sent { delivery_id, replayed, outbound_ids, attempt_count }` -> persist final sent state on delivery worker's action row; `outbound_ids` holds `provider_message_id`, `provider_chat_id`, `provider_tracking_id`, `provider_immutable_id`.
   - `LiveDeliveryDisabled` -> do not retry; live outreach is off (`live_providers_disabled` / `LiveDeliveryGate::Disabled` / missing `COMET_UNIPILE_LIVE_DELIVERY=enabled`).
   - `UnsupportedCapability` -> permanent non-retryable refusal (e.g. native LinkedIn newsletter, batch > 50, non-InMail LinkedIn account, channel mismatch).
   - `AlreadyInFlight` -> another worker owns this `correlation_id`; do not resend.
   - `Throttled { retry_after_at, .. }` -> reschedule retry strictly at or after `retry_after_at` using the same `correlation_id`. Early retries are blocked locally with zero HTTP calls.
   - `Disconnected { account_status, .. }` -> `unipile_accounts.status` has been updated (`credentials_required` or `restricted`). Pause/hold retries until the owner reconnects (`status = 'ok'`).
   - `TransientFailure { retry_after_at, .. }` -> provably pre-dispatch failure (TCP connect error, read-only LinkedIn user lookup 5xx, or explicit pre-dispatch `503`). Safe to retry with exponential backoff using the same `correlation_id`.
   - `PermanentFailure` -> non-retryable provider/input rejection (`400`/`404`/`422`, e.g. `errors/cannot_resend_yet`). Do not retry.
   - `Uncertain` -> **AMBIGUOUS OUTCOME** (write timeout, post-write I/O error, `500`/`502`/`504`, malformed 2xx missing outbound IDs). **Blind resend is forbidden** and blocked locally by `deliver()`. Call `adapter.reconcile(workspace_id, &client, correlation_id)`:
     - `ConfirmedSent { outbound_ids, .. }` -> delivery transitioned `uncertain -> sent` with recovered IDs.
     - `StillUncertain` -> hold for operator review or later reconciliation; **never** blind-resend.
     - `RetryReconcileLater { retry_after_at, .. }` -> schedule another `reconcile()` attempt later.
5. **Worker crash recovery**: Call `adapter.mark_stale_in_flight_uncertain(workspace_id, stale_before)` to move abandoned `in_flight` rows into `uncertain` so the worker reconciles them instead of blindly resending.

### Worker-to-Adapter Bridge (`src/provider.rs`, `src/unipile_dispatch.rs`)

`src/provider.rs` and `src/unipile_dispatch.rs` bridge delivery worker's durable `Worker<P>` to `UnipileOutboundAdapter` through a strictly disabled-by-default `Provider` seam:

- **Tenant- and action-scoped contract (`src/provider.rs`)**:
  - `Message` carries `workspace_id`, `action_id`, stable touch `key`, `sender_id`, `channel`, approved `recipient`, `subject`, and `body`.
  - `Provider::lookup_in(&Lookup { workspace_id, action_id, key, sender_id })` passes tenant and action context for reconciliation/lookup without breaking `Simulation`'s `lookup(key)` implementation.
  - `Provider::dispatch_mode()` defaults to `DispatchMode::SimulationOnly`.
- **Disabled by default (`delivery::work` and `UnipileDispatchProvider::disabled`)**:
  - `delivery::work` remains wired exclusively to `Simulation(db)` with `DispatchMode::SimulationOnly`; no environment variable or command can enable live Unipile dispatch in production.
  - `UnipileDispatchProvider::disabled(db)` uses `LiveDeliveryGate::Disabled` and `DispatchMode::SimulationOnly`, refusing every `send` and `lookup_in` call with zero HTTP requests and zero silent fallback to `Simulation`.
  - PostgreSQL constraints `sender_accounts.live_providers_disabled`, `delivery_jobs.provider = 'simulation'`, and simulation-only `actions.status` remain strictly enforced.
- **Explicit local loopback integration seam**:
  - `UnipileDispatchProvider::loopback_with_env_lookup(db, lookup)` and `UnipileDispatchProvider::loopback_with_client(db, client)` construct a test-only provider with `LiveDeliveryGate::SimulatedLoopbackOnly` and `DsnPolicy::LoopbackHttpOnly` (rejecting any non-loopback or production HTTPS target). There is no `AuthorizedLive` constructor on the dispatch bridge.
  - Under `DispatchMode::UnipileLoopbackOnly`, `evaluate_loopback_hold` re-evaluates all PostgreSQL approval, contact-version, suppression, audience, author-authority, recipient, daily-limit, `credential_ref`, and active `unipile_accounts.status = 'ok'` guards while `live_providers_disabled` keeps `sender_accounts.enabled = false`, and refuses `provider = 'simulation'` touches rather than silently simulating them.
  - `send` maps touches to `comet:touch:<touch_id>` linked via `unipile_deliveries.action_id = actions.id` (`email` -> `OutboundPayload::Email`, `linkedin` without subject -> `LinkedinMessage`, `linkedin` with subject -> `LinkedinInmail`).
  - `lookup_in` reads `unipile_deliveries` by `(workspace_id, correlation_id)`: `sent` -> `Answer::Delivered`; `permanent_failure` / still-`disconnected` -> `Answer::Refused`; `transient_failure` / `throttled` past `retry_after_at` -> `Answer::NotReceived` (blocking early retries while `retry_after_at > now`); stale `in_flight` -> `mark_stale_in_flight_uncertain` then `reconcile`; `uncertain` -> `reconcile` (`ConfirmedSent` -> `Answer::Delivered`, otherwise `Answer::Unknown`, never `Answer::NotReceived`).

---

## Integration Contract with integration (Reply Ingestion & Webhooks)

Migration `0007_unipile.sql` exposes the additive `unipile_accounts` table:

- `workspace_id uuid NOT NULL`
- `sender_id uuid NOT NULL` with `FOREIGN KEY (workspace_id, sender_id) REFERENCES sender_accounts(workspace_id, id)`
- `provider_account_id text NOT NULL UNIQUE`
- `disconnected_at timestamptz` (nullable)
- Partial unique index `unipile_accounts_active_sender(workspace_id, sender_id) WHERE disconnected_at IS NULL`

All additional columns (`provider_type`, `status`, `provider_status`, `capabilities`, timestamps) carry safe defaults so minimal inserts `(workspace_id, sender_id, provider_account_id)` and direct `disconnected_at` updates work without coupling.

Lookup query for inbound webhook routing in integration:

```sql
SELECT workspace_id, sender_id, status, disconnected_at
FROM unipile_accounts
WHERE provider_account_id = $1;
```

Ignore inbound message ingestion when `disconnected_at IS NOT NULL`.

### Webhook Verification & Account Lifecycle Helpers

`src/unipile.rs` provides reusable helpers for integration's webhook router (without exposing an unauthenticated public route in `main.rs` before ingress is wired):

- `unipile::verify_unipile_signature(secret, header, raw_body, now, max_skew_secs)` — validates `unipile-signature: t=<unix>,v0=<hex>` using `HMAC-SHA256(secret, "{t}.{raw_body}")` in constant time with replay-window enforcement.
- `unipile::verify_custom_auth_header(expected_secret, provided)` — constant-time comparison for custom `Unipile-Auth` webhook headers.
- `UnipileAccountService::handle_hosted_auth_notify(&db, &client, &payload)` — primary coordination entrypoint for separately written authenticated `notify_url` callbacks; enforces single-use unexpired `state_hash`, reconnect target match, channel compatibility, and verified mailbox/LinkedIn identity match against `sender_accounts.address`.
- `UnipileAccountService::handle_signed_hosted_auth_notify(...)` and `handle_signed_hosted_auth_notify_with_allowlist(...)` — resolve the workspace-allowlisted client from the pending session's `state_hash`, verify `unipile-signature` against `<ALIAS>_WEBHOOK_SECRET` before any Unipile API call, and complete binding through the same verified flow.
- `UnipileAccountService::apply_account_status_webhook(&db, &payload)` — applies `CREATION_SUCCESS`, `OK`, `RECONNECTED`, `CREDENTIALS`, `STOPPED`, and `DELETED` transitions without allowing unsolicited webhooks to undo an explicit owner disconnect.

---

## Testing & Separate Live Authorization Prerequisites

1. **Automated contract and worker-dispatch integration tests (simulated loopback provider only)**:
   - `cargo test --locked` runs all `src/unipile_test.rs` adapter contract tests and `src/unipile_dispatch_test.rs` worker-to-Unipile loopback dispatch tests against ephemeral `127.0.0.1` Axum mock Unipile servers and disposable PostgreSQL 18 databases using fictional data only.
2. **Before any real Unipile account access or live delivery test** (strictly outside integration):
   - Confirm written authorization for a specific Unipile workspace, sender account, and test recipient(s).
   - Verify the exact Unipile account's actual channel limits, Premium/Sales Navigator InMail entitlements, and custom header preservation (`X-Comet-Correlation-Id`) against that authorized account.
   - Lift `sender_accounts.live_providers_disabled` via a deliberate, reviewed migration, wire `UnipileOutboundAdapter` into delivery worker's worker with `LiveDeliveryGate::AuthorizedLive`, and explicitly enable `COMET_UNIPILE_LIVE_DELIVERY=enabled` on the authorized server.
