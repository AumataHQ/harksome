> This document describes the V1 simulation release. For the current restricted deployment, see [Unipile V2 setup and rollback](unipile-v2.md).

# Unipile Account Callbacks (integration)

Harksome wires Unipile's account lifecycle callbacks on two dedicated, fail-closed routes in `src/account_callbacks.rs`, cleanly separated from inbound message/reply ingestion at `POST /webhooks/unipile`:

- `POST /webhooks/unipile/account-status` — separately authenticated Unipile Account Status webhook receiver.
- `POST /webhooks/unipile/hosted-auth` — isolated, auth-verified Hosted Auth completion (`notify_url`) callback receiver bound by high-entropy single-use server state, workspace-scoped server credential allowlisting, authoritative provider lookup, and mailbox/LinkedIn identity proof.

Both routes stay **disabled and fail closed (`503 Service Unavailable`)** until explicitly enabled and configured by the server owner. Real outbound outreach remains disabled (`live_providers_disabled`, `external_delivery: false`), and Harksome hosts no models.

---

## Owner Configuration

Configuration follows the same server-environment conventions as inbound webhook ingestion (`src/inbound.rs`) and Harksome's per-workspace credential allowlist:

### 1. Account Status Webhook (`POST /webhooks/unipile/account-status`)

| Variable | Required | Purpose |
|---|---|---|
| `COMET_UNIPILE_ACCOUNT_STATUS_ENABLED` | Yes (`1` or `true`) | Explicit route switch. Unset, `0`, or `false` keeps the route disabled (`503`) even if secrets exist in the environment. |
| `COMET_UNIPILE_ACCOUNT_STATUS_SECRET` | One or both secrets | Signing secret (`>= 16` bytes, no NUL/CR/LF) for `unipile-signature: t=<unix_seconds>,v0=<hex>` HMAC-SHA256 over `"{t}.{raw_body}"`. |
| `COMET_UNIPILE_ACCOUNT_STATUS_AUTH` | One or both secrets | Shared secret (`>= 16` bytes, no NUL/CR/LF) for Unipile's custom `Unipile-Auth` header (`POST /api/v1/webhooks` `headers`). |
| `COMET_UNIPILE_ACCOUNT_STATUS_MAX_SKEW_SECS` | Optional (default `300`) | Maximum allowed absolute replay skew in seconds (`1..=86400`) on `unipile-signature`. Falls back to `COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS` if set. |

Security rules:

- **Separate authentication:** Account status uses its own `COMET_UNIPILE_ACCOUNT_STATUS_*` credentials and does not accept `COMET_UNIPILE_WEBHOOK_SECRET` / `COMET_UNIPILE_WEBHOOK_AUTH` or Hosted Auth credentials.
- **Fail closed on startup:** Setting `COMET_UNIPILE_ACCOUNT_STATUS_ENABLED=1` without at least one valid secret (`>= 16` bytes) aborts startup.
- **No downgrade:** If both `COMET_UNIPILE_ACCOUNT_STATUS_SECRET` and `COMET_UNIPILE_ACCOUNT_STATUS_AUTH` are set, **both** headers must validate on every request. Duplicate auth headers are rejected (`401`).
- **Bounded body & safe responses:** Bodies over 256 KiB return `413 Payload Too Large`; raw or JSON NUL bytes return `400 Bad Request`; responses return only `{"ok": true, "outcome": "processed" | "duplicate" | "unmatched" | "ignored"}` or generic error messages without internal workspace, sender, or account IDs.

### 2. Hosted Auth Completion (`POST /webhooks/unipile/hosted-auth`)

| Variable | Required | Purpose |
|---|---|---|
| `COMET_UNIPILE_HOSTED_AUTH_ENABLED` | Yes (`1` or `true`) | Explicit route switch. Unset, `0`, or `false` keeps the route disabled (`503`) even if notify URL, allowlist, or secrets exist. |
| `COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL` | Yes when enabled | Exact server-configured callback URL sent as `notify_url` in `POST /api/v1/hosted/accounts/link`. Must end with path `/webhooks/unipile/hosted-auth` and contain no embedded credentials, query string, or fragment. In production (`DsnPolicy::ProductionHttpsOnly`) it must be a public `https://` hostname (no loopback or IP literals). In simulated loopback mode (`COMET_UNIPILE_SIMULATED_LOOPBACK=1`) it must be loopback `http://` only. |
| `COMET_UNIPILE_WORKSPACE_ALLOWLIST` | Yes when enabled | Fail-closed JSON object mapping exact workspace UUIDs to dedicated `env:UNIPILE_<ALIAS>` server aliases (for example `{"<ws_uuid>":["env:UNIPILE_WS1_MAIL"]}`). Rejects wildcards, non-UUID keys, non-`UNIPILE_` variable names, suffixed names (`_API_KEY`/`_DSN`/`_WEBHOOK_SECRET`/`_NOTIFY_URL`), and aliases shared across workspaces. |
| `COMET_UNIPILE_HOSTED_AUTH_SECRET` | One or more auth controls | Route-level `>= 16`-byte HMAC-SHA256 signing secret (`unipile-signature`). Mutually exclusive with `COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1` to avoid signature header ambiguity. |
| `COMET_UNIPILE_HOSTED_AUTH_AUTH` | One or more auth controls | Route-level `>= 16`-byte custom `Unipile-Auth` shared secret. Can be combined with either `COMET_UNIPILE_HOSTED_AUTH_SECRET` or `COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1` (all configured controls must pass — no downgrade). |
| `COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE` | One or more auth controls (`1`/`true`) | Verifies `unipile-signature` against the pending session's workspace-allowlisted `<ALIAS>_WEBHOOK_SECRET` before returning `duplicate`/`409` or making any provider API call (matches Harksome's per-alias signing contract). |
| `COMET_UNIPILE_HOSTED_AUTH_MAX_SKEW_SECS` | Optional (default `300`) | Replay window (`1..=86400`) for `unipile-signature`. Falls back to `COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS`. |
| `COMET_UNIPILE_HOSTED_AUTH_SUCCESS_REDIRECT_URL` | Optional | Server-configured `success_redirect_url` for Hosted Auth links (same policy rules; never accepted per request over `/api/command`). |
| `COMET_UNIPILE_HOSTED_AUTH_FAILURE_REDIRECT_URL` | Optional | Server-configured `failure_redirect_url` for Hosted Auth links (same policy rules; never accepted per request over `/api/command`). |

Dedicated per-alias server variables resolved strictly after `(workspace_id, credential_ref)` passes `COMET_UNIPILE_WORKSPACE_ALLOWLIST` (no raw `<ALIAS>` fallback and no global `UNIPILE_DSN` / `UNIPILE_WEBHOOK_SECRET` fallback):

- `<ALIAS>_API_KEY` (required)
- `<ALIAS>_DSN` (required)
- `<ALIAS>_WEBHOOK_SECRET` (required when `COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1`)
- `<ALIAS>_NOTIFY_URL` (optional)

Security rules:

- **Fail closed on startup:** Setting `COMET_UNIPILE_HOSTED_AUTH_ENABLED=1` without a valid `COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL`, a valid `COMET_UNIPILE_WORKSPACE_ALLOWLIST`, AND at least one configured authentication control (`_SECRET`, `_AUTH`, and/or `_ALIAS_SIGNATURE=1`) aborts startup.
- **No arbitrary callback or redirect URLs:** `unipile_connect_start` and `unipile_reconnect_start` on `/api/command` refuse caller-supplied `notify_url`, `success_redirect_url`, and `failure_redirect_url` arguments; URLs come exclusively from validated server environment variables. Query strings on `notify_url` are forbidden so static secrets cannot be embedded in callback URLs.
- **High-entropy single-use state + authoritative lookup + identity match:** Each connect/reconnect session generates a 244-bit random `state_token` (`uni_<64 hex>`), stores only its SHA-256 digest in `unipile_connect_sessions.state_hash`, and sends it to Unipile in `name`. On callback, Harksome verifies all configured webhook auth headers (including `<ALIAS>_WEBHOOK_SECRET` before revealing `duplicate` or `409`), hashes `name`, resolves `(workspace_id, sender_id)` exclusively from `unipile_connect_sessions`, verifies the sender's `credential_ref` against `COMET_UNIPILE_WORKSPACE_ALLOWLIST`, calls `GET /api/v1/accounts/{account_id}` directly against that workspace's allowlisted Unipile DSN/API key, verifies exact `remote.id`, channel compatibility, non-deleted state, AND authoritative identity match (`connection_params.mail.username`/`mail.email` for email; `connection_params.im.publicIdentifier`/`im.id` for LinkedIn — never unverified display `name`) against `sender_accounts.address`, stores `capabilities.verified_identity`, invalidates pre-existing approved plans on initial bind, cancels superseded open sessions, and atomically claims the single-use session.
- **Zero secret persistence:** Raw callback bodies and Hosted Auth `state_token` values are never persisted in `unipile_account_callbacks`, `events`, or `commands`, and are redacted in `Debug` output (`[REDACTED]`).

---

## Supported Payloads & Lifecycle Guarantees

### Hosted Auth Notify (`POST /webhooks/unipile/hosted-auth`)

- **Unipile v1 Hosted Auth `notify_url` payloads:**
  - Completion: `{"status": "CREATION_SUCCESS" | "RECONNECTED" | "OK", "account_id": "acc_...", "name": "<state_token>"}`
  - Failure: `{"status": "CREATION_FAIL" | "RECONNECT_FAIL" | "FAILED" | "ERROR" | "CANCELLED", "account_id": null, "name": "<state_token>"}` (atomically cancels the open session and records `unipile.connect_failed`; ignored if the session already completed).
- **Unipile v2 event envelope:** `{"type": "account.add" | "account.reconnect" | "account.add.failed" | "account.reconnect.failed", "account_id": "...", "state": "<state_token>", "payload": {...}}`.

### Account Status (`POST /webhooks/unipile/account-status`)

- **Unipile v1 nested `AccountStatus` envelope:** `{"AccountStatus": {"account_id": "acc_...", "account_type": "LINKEDIN", "message": "CREDENTIALS"}}` (`OK`, `CREATION_SUCCESS`, `CREATION_FAIL`, `RECONNECTED`, `SYNC_SUCCESS`, `SYNC_DONE`, `CONNECTING`, `CREDENTIALS`, `STOPPED`, `ERROR`, `RESTRICTED`, `DELETED`, `DISCONNECTED`).
- **Unipile v2 Event Object envelope:** `{"id": "evt_...", "created_at": "...", "account_id": "acc_...", "account_provider": "LINKEDIN", "type": "account.status.running" | "account.status.disconnected" | "account.status.errored" | "account.status.degraded" | "account.status.partial" | "account.status.connecting" | "account.status.restricted" | "account.reconnect" | "account.remove" | "account.add", "payload": {...}}`.
- **Flat v1 / struct shape:** `{"account_id": "acc_...", "status": "CREDENTIALS", "account_type": "GOOGLE_OAUTH"}` (and `event: "account_status"`).
- **Non-account events safely ignored:** Messaging/email payloads (`message.new`, `email.new`, `message_received`, `mail_received`, etc.) are deduplicated and acknowledged as `{"ok": true, "outcome": "ignored"}` without mutating accounts.

### Tenant Isolation, Deduplication, Crossover & Stale Guards

1. **No body-supplied tenant trust:** `workspace_id`, `workspace`, `tenant_id`, and `sender_id` in callback JSON are always ignored. Hosted Auth resolves tenant/sender exclusively via `unipile_connect_sessions.state_hash`; Account Status resolves tenant/sender exclusively via `unipile_accounts.provider_account_id`. Unknown accounts on Account Status return `unmatched` and never create bindings.
2. **Account crossover & identity protection:** Reconnect sessions enforce exact `target_provider_account_id` matching before calling Unipile; create flows enforce workspace allowlisting, global `UNIQUE(provider_account_id)`, single active account per sender, authoritative `GET /api/v1/accounts/{id}` verification, channel compatibility, and verified mailbox/LinkedIn identity match against `sender_accounts.address`; Account Status validates `account_type` against `sender_accounts.channel` and records mismatches (`unipile.account_status_mismatch`) without mutating `unipile_accounts`.
3. **Durable deduplication (migration `0009`):** `unipile_account_callbacks` enforces `UNIQUE (callback_kind, dedup_key)` atomically inside the workspace-locked transaction. Authenticated retries of completed Hosted Auth callbacks for the same `(state_token, account_id)` return `duplicate` with zero provider calls; replaying a consumed `state_token` for a different `account_id` returns `401`. Account Status deduplicates by provider event ID, event timestamp, signature timestamp, or workspace-locked state idempotency while still permitting genuine future status recurrences (e.g., `ok -> CREDENTIALS -> ok -> CREDENTIALS`).
4. **Explicit disconnect and stale-notification protection:**
   - Once an owner disconnects an account (`disconnected_at IS NOT NULL`), all open connect/reconnect sessions for that sender are cancelled and no unsolicited `AccountStatus` webhook (`OK`, `RECONNECTED`, `SYNC_SUCCESS`, `account.status.running`, etc.) can clear `disconnected_at` or re-enable the account.
   - Retried Hosted Auth callbacks for an already-completed session return `duplicate` without modifying `unipile_accounts`.
   - Remote `DELETED` / `account.remove` sets `status = 'deleted'` and `disconnected_at`, cancels open reconnect sessions targeting that account, and invalidates approved plans referencing the sender.
   - Out-of-order Account Status webhooks older than the last applied provider timestamp (`occurred_at`) or older than `reconnected_at`, as well as late `CREATION_SUCCESS` notifications for an already-`ok` account, are recorded as `stale` and ignored.

---

## Testable Local Loopback Scenario

All tests use disposable local PostgreSQL 18, fictional data, and loopback HTTP (`127.0.0.1`) only — never real provider endpoints or credentials.

### Automated Contract & Loopback HTTP Tests

Run the Rust integration tests in `src/account_callbacks.rs` (which spin up an ephemeral loopback fake Unipile provider and Harksome's callback router on `127.0.0.1:0`):

```sh
export DATABASE_URL='postgres://postgres:disposable@127.0.0.1:5432/comet_test'
cargo test --locked account_callbacks::tests
```

### Interactive Local Loopback Walkthrough

1. **Start a disposable fake Unipile provider on `127.0.0.1:18089`** (accepting `X-API-KEY: fictional-key`, handling `POST /api/v1/hosted/accounts/link` — recording `name` as the `state_token` — and `GET /api/v1/accounts/acc_local_1` returning `{"id":"acc_local_1","type":"GOOGLE_OAUTH","sources":[{"id":"s1","status":"CREATION_SUCCESS"}],"connection_params":{"mail":{"username":"desk@example.invalid"}}}`).

2. **Initialize a disposable workspace and start Harksome in loopback mode** (keep secrets in temporary shell variables only):

```sh
export DATABASE_URL='postgres://postgres:disposable@127.0.0.1:5432/comet_test'
export COMET_PORT=4317
export COMET_UNIPILE_SIMULATED_LOOPBACK=1

INIT_JSON=$(COMET_SEED=0 target/debug/comet init 'Local Callback Test')
WORKSPACE_ID=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["workspace_id"])' <<<"$INIT_JSON")
COMET_HUMAN=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["human_token"])' <<<"$INIT_JSON")

export COMET_UNIPILE_WORKSPACE_ALLOWLIST="{\"$WORKSPACE_ID\":[\"env:UNIPILE_LOCAL\"]}"
export UNIPILE_LOCAL_API_KEY='fictional-key'
export UNIPILE_LOCAL_DSN='http://127.0.0.1:18089'
export UNIPILE_LOCAL_WEBHOOK_SECRET='fictional-ws-alias-webhook-sec-01'

export COMET_UNIPILE_ACCOUNT_STATUS_ENABLED=1
export COMET_UNIPILE_ACCOUNT_STATUS_SECRET='fictional-status-signing-secret-01'
export COMET_UNIPILE_ACCOUNT_STATUS_AUTH='fictional-status-auth-header-0001'

export COMET_UNIPILE_HOSTED_AUTH_ENABLED=1
export COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL='http://127.0.0.1:4317/webhooks/unipile/hosted-auth'
export COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1
export COMET_UNIPILE_HOSTED_AUTH_AUTH='fictional-hosted-auth-header-0001'

target/debug/comet serve
```

3. **Create a disabled Unipile email sender and start a Hosted Auth connect session (owner-only `/api/command`):**

```sh
SENDER_ID=$(curl -fsS http://127.0.0.1:4317/api/command \
  -H "Authorization: Bearer $COMET_HUMAN" \
  -H "Idempotency-Key: $(uuidgen)" \
  -H 'Content-Type: application/json' \
  -d '{"name":"sender_save","arguments":{"name":"Local Desk","channel":"email","address":"desk@example.invalid","provider":"unipile","credential_ref":"env:UNIPILE_LOCAL","enabled":false}}' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')

curl -fsS http://127.0.0.1:4317/api/command \
  -H "Authorization: Bearer $COMET_HUMAN" \
  -H "Idempotency-Key: $(uuidgen)" \
  -H 'Content-Type: application/json' \
  -d "{\"name\":\"unipile_connect_start\",\"arguments\":{\"sender_id\":\"$SENDER_ID\"}}"
```

Passing `"notify_url": "http://127.0.0.1:9999/other"` in `unipile_connect_start` is refused with `400 Bad Request`; Harksome only uses the validated server-configured `COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL`. Read the generated `STATE_TOKEN` (`name`) recorded by the local fake provider on `POST /api/v1/hosted/accounts/link`.

4. **Simulate an authenticated Hosted Auth `notify_url` callback and verify deduplication:**

```sh
HA_BODY="{\"status\":\"CREATION_SUCCESS\",\"account_id\":\"acc_local_1\",\"name\":\"$STATE_TOKEN\"}"
HA_TS=$(date +%s)
HA_SIG=$(python3 -c 'import hashlib,hmac,sys; s,t,b=sys.argv[1:]; print(f"t={t},v0="+hmac.new(s.encode(),f"{t}.{b}".encode(),hashlib.sha256).hexdigest())' \
  "$UNIPILE_LOCAL_WEBHOOK_SECRET" "$HA_TS" "$HA_BODY")

# First delivery verifies signature + auth header + allowlist + GET /api/v1/accounts/acc_local_1 + mailbox match
curl -fsS http://127.0.0.1:4317/webhooks/unipile/hosted-auth \
  -H 'Content-Type: application/json' \
  -H "unipile-signature: $HA_SIG" \
  -H "Unipile-Auth: $COMET_UNIPILE_HOSTED_AUTH_AUTH" \
  -d "$HA_BODY"
# -> {"ok":true,"outcome":"processed"}

# Retry returns duplicate with zero extra provider HTTP calls
curl -fsS http://127.0.0.1:4317/webhooks/unipile/hosted-auth \
  -H 'Content-Type: application/json' \
  -H "unipile-signature: $HA_SIG" \
  -H "Unipile-Auth: $COMET_UNIPILE_HOSTED_AUTH_AUTH" \
  -d "$HA_BODY"
# -> {"ok":true,"outcome":"duplicate"}
```

5. **Simulate signed Account Status webhooks (`OK`, then disconnect + stale `RECONNECTED`):**

```sh
BODY='{"AccountStatus":{"account_id":"acc_local_1","account_type":"GOOGLE_OAUTH","message":"OK"}}'
TS=$(date +%s)
SIG=$(python3 -c 'import hashlib,hmac,sys; s,t,b=sys.argv[1:]; print(f"t={t},v0="+hmac.new(s.encode(),f"{t}.{b}".encode(),hashlib.sha256).hexdigest())' \
  "$COMET_UNIPILE_ACCOUNT_STATUS_SECRET" "$TS" "$BODY")

curl -fsS http://127.0.0.1:4317/webhooks/unipile/account-status \
  -H 'Content-Type: application/json' \
  -H "unipile-signature: $SIG" \
  -H "Unipile-Auth: $COMET_UNIPILE_ACCOUNT_STATUS_AUTH" \
  -d "$BODY"
# -> {"ok":true,"outcome":"processed"}

# Disconnect locally as owner
curl -fsS http://127.0.0.1:4317/api/command \
  -H "Authorization: Bearer $COMET_HUMAN" \
  -H "Idempotency-Key: $(uuidgen)" \
  -H 'Content-Type: application/json' \
  -d "{\"name\":\"unipile_account_disconnect\",\"arguments\":{\"sender_id\":\"$SENDER_ID\",\"revoke_remote\":false}}"

# A subsequent signed AccountStatus OK/RECONNECTED cannot re-enable the disconnected account
BODY2='{"AccountStatus":{"account_id":"acc_local_1","account_type":"GOOGLE_OAUTH","message":"RECONNECTED"}}'
TS2=$(date +%s)
SIG2=$(python3 -c 'import hashlib,hmac,sys; s,t,b=sys.argv[1:]; print(f"t={t},v0="+hmac.new(s.encode(),f"{t}.{b}".encode(),hashlib.sha256).hexdigest())' \
  "$COMET_UNIPILE_ACCOUNT_STATUS_SECRET" "$TS2" "$BODY2")

curl -fsS http://127.0.0.1:4317/webhooks/unipile/account-status \
  -H 'Content-Type: application/json' \
  -H "unipile-signature: $SIG2" \
  -H "Unipile-Auth: $COMET_UNIPILE_ACCOUNT_STATUS_AUTH" \
  -d "$BODY2"
# -> {"ok":true,"outcome":"ignored"}
```
